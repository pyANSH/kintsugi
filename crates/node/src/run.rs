//! `kin run`: works on one job with headless Claude Code, session after session, until the job is closed.
//!
//! The sessions are journalled by the hooks of [`hook`], which are handed to `claude` in a settings file of their own, so
//! nobody's settings change. A `kin mcp` next to each session keeps the lease on the job for as long as that session lives,
//! even if this process does not.
//!
//! The state is all in the journal: this process can be killed at any moment, and the same command goes on. It may run for
//! days, so while it waits it puts up with a store that is away and with a new `kin` in the place of its own.
//!
//! Claude Code uses the login it has. API keys are taken out of its environment, and if it still says that it would
//! use something else than a subscription, no session begins. What it does not say, the hook sees before the first request.
use crate::cluster::{self, Home};
use crate::crc::crc32c;
use crate::hook::{self, program, Scope, SessionFiles, JOB_WAIT, RUN_SESSION, WOULD_BILL};
use crate::local::{ctrl_z, make_dir, private_dir, random, Closer};
use crate::mcp::effects::{steps_done, Call};
use crate::mcp::journal::{clip, in_words, now, open_step, remaining, Journal, No, Plan, AGENT, MAX_GOAL};
use crate::mcp::store::{Place, Store};
use crate::{count, files, Result};
use kintsugi_core::engine::{Millis, Run, RunStatus, StepState};
use nix::sys::signal::{raise, Signal};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::ffi::OsString;
use std::fs::{self, File, TryLockError};
use std::io::Write as _;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::pin::pin;
use std::process::{ExitCode, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::Relaxed};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{ChildStderr, Command};
use tokio::signal::unix::{signal, SignalKind};
use tokio::time::{sleep, timeout};

#[derive(clap::Args, Debug)]
pub struct Args {
    /// Names the job. The same key goes on with the same job
    #[arg(long)]
    pub key: String,
    /// Give up after this many restarts in a row that finished no step, and leave the job open
    #[arg(long, value_name = "N", default_value_t = 5)]
    pub max_restarts: u32,
    /// At a usage limit, wait until it is over and go on, instead of ending with 75
    #[arg(long)]
    pub wait: bool,
    /// Go on in the background, so that the terminal or the chat can be closed. Includes --wait
    #[arg(long)]
    pub background: bool,
    /// Take the job from the session that has it now, which must have stopped working on it. This
    /// counts only until `kin run` has to wait for something
    #[arg(long)]
    pub take: bool,
    /// How many milliseconds a minute of waiting for a limit has, for tests
    #[arg(long, hide = true, default_value_t = 60_000)]
    pub minute: u64,
    /// Folder of the local store [default: ~/.local/share/kintsugi]
    #[arg(long)]
    pub data: Option<PathBuf>,
    /// The Claude Code program
    #[arg(long, default_value = "claude")]
    pub claude: PathBuf,
    #[command(flatten)]
    pub scope: Scope,
    /// The goal, then options for claude, e.g. "fix the tests" --permission-mode acceptEdits --allowedTools 'Bash(npm *)'
    #[arg(last = true, required = true, value_names = ["GOAL", "CLAUDE OPTIONS"])]
    pub goal: Vec<OsString>,
}

/// How long a session may take to end when it is told to.
const FAREWELL: Duration = Duration::from_secs(5);
/// How long another session has to take its job up again after a wait. See [`Journal::renew`].
const AFTER_YOU: Duration = Duration::from_secs(3);
/// The job is open and only time is missing. `EX_TEMPFAIL`.
const USAGE_LIMIT: u8 = 75;
/// Set for the process that `--background` leaves behind.
const DETACHED: &str = "KIN_RUN_DETACHED";
/// Options of `claude` that only this program can give, since it reads the output and names the session.
const OURS: [&str; 3] = ["--output-format", "--input-format", "--session-id"];

pub async fn run(args: Args, home: Option<&Home>) -> ExitCode {
    let ended = if args.background && std::env::var_os(DETACHED).is_none() {
        detach(&args, home).await
    } else {
        until_stopped(args, home).await
    };
    ended.unwrap_or_else(|e| {
        eprintln!("kin run: {e}");
        ExitCode::FAILURE
    })
}

/// The session that is open now, for the one who has to end it.
#[derive(Default)]
struct Stage {
    /// The process, or 0.
    claude: AtomicU32,
    /// No other session may begin.
    over: AtomicBool,
}

/// Ctrl-C and the like end the session too, since it cannot do without the settings that this process gave it.
async fn until_stopped(args: Args, home: Option<&Home>) -> Result<ExitCode> {
    let (mut interrupt, mut terminate) = (signal(SignalKind::interrupt())?, signal(SignalKind::terminate())?);
    let stage = Stage::default();
    let mut driven = pin!(drive(args, home, &stage));
    let code = tokio::select! {
        ended = &mut driven => return ended,
        _ = interrupt.recv() => 130,
        _ = terminate.recv() => 143,
    };
    stage.over.store(true, Relaxed);
    let pid = stage.claude.load(Relaxed);
    if pid != 0 {
        cluster::signal(pid, Signal::SIGTERM)?;
        let _ = timeout(FAREWELL, driven).await;
    }
    say("stopped. The job stays open");
    Ok(ExitCode::from(code))
}

/// Ctrl-Z stops this process, but not before it has closed the store, which others may need meanwhile.
async fn on_ctrl_z(store: Option<Closer>) -> std::io::Result<()> {
    let mut pressed = ctrl_z()?;
    while pressed.recv().await.is_some() {
        let stop = || {
            let _ = raise(Signal::SIGSTOP);
        };
        match &store {
            Some(store) => store.close(stop).await,
            None => stop(),
        }
    }
    Ok(())
}

async fn drive(args: Args, home: Option<&Home>, stage: &Stage) -> Result<ExitCode> {
    program()?;
    let (goal, options) = args.goal()?;
    let is_ours =
        |option: &&OsString| option.to_str().and_then(|o| o.split('=').next()).is_some_and(|o| OURS.contains(&o));
    if let Some(option) = options.iter().find(is_ours) {
        return Err(format!("leave out {}: `kin run` sets it itself", option.display()).into());
    }
    let place = Place::new(args.data.clone(), home)?;
    let _alone = lock(&place.files(), &args.key)?;
    let mut journal = Journal::new(Store::open(place)?);
    tokio::spawn(on_ctrl_z(journal.store.closer()));
    // Now it has to answer. Later it may be away for a while.
    let before = journal.store.run_by_key(&args.key).await?;
    if let Some(run) = &before {
        is_same_job(&journal, run, goal)?;
    }
    let was_closed = before.is_some_and(|run| matches!(run.status, RunStatus::Done(_)));

    // In a row, without a finished step in between.
    let (mut restarts, mut refusals, mut done_before) = (0, 0, 0);
    // Ends with the first wait, however short: who has the job after that may be at work on it.
    let mut take = args.take;
    let mut seen = Session::default();
    loop {
        let job = look(&mut journal, &args.key, &mut take).await?;
        if let Some(run) = &job {
            is_same_job(&journal, run, goal)?;
        }
        match job.as_ref().map(|run| &run.status) {
            Some(RunStatus::Done(Ok(result))) => {
                println!("{result}");
                say(if was_closed { "this job was closed before. Other work needs another key" } else { "job closed" });
                return Ok(ExitCode::SUCCESS);
            }
            Some(RunStatus::Done(Err(why))) => return Err(format!("the job failed: {why}").into()),
            Some(RunStatus::Cancelled(why)) => return Err(format!("the job was cancelled: {why}").into()),
            _ => {}
        }
        let done = job.as_ref().map_or(0, steps_done);
        let steps = count(done, "step", "steps");
        if let Some(why) = seen.fatal() {
            return Err(format!("{why}. The job stays open, {steps} done").into());
        }
        if done > done_before {
            (restarts, refusals, done_before) = (0, 0, done);
        }
        if let Some(resets_at) = seen.limit().filter(|_| args.wait || args.background) {
            let again = next_try(resets_at, refusals, now(), args.minute);
            say(&format!("claude: {}", seen.text));
            say(&format!(
                "usage limit reached, {steps} done. Trying again in {}",
                in_words(again.saturating_sub(now()))
            ));
            refusals += 1;
            until(again).await;
            seen = Session::default();
            continue;
        }
        if let Some(resets_at) = seen.limit() {
            let when = resets_at.map_or("once it has reset".to_owned(), |at| {
                format!("in {}", in_words(at.saturating_mul(1000).saturating_sub(now())))
            });
            say(&format!("claude: {}", seen.text));
            say(&format!("usage limit reached. The job stays open, {steps} done. Run the same command again {when}"));
            return Ok(ExitCode::from(USAGE_LIMIT));
        }
        if let Some(run) = job.as_ref().filter(|run| run.status == RunStatus::Waiting) {
            if !seen.text.is_empty() {
                say(&format!("claude: {}", seen.text));
            }
            seen.tell_wait(&journal.store, run);
            // Costs nothing: no session is open meanwhile.
            take = false;
            while look(&mut journal, &args.key, &mut take).await?.is_some_and(|run| run.status == RunStatus::Waiting) {
                sleep(Duration::from_secs(1)).await;
            }
            sleep(AFTER_YOU).await;
            seen = Session::default();
            continue;
        }
        // Another session may have come at any time. A new one would shut it out, but not stop what it is doing.
        if !take && job.as_ref().is_some_and(|run| is_busy(&journal, run)) {
            say("a session is at work on this job, or was within the last minute. Waiting for it to end. To take \
                 the job from it, start this again with --take");
            while look(&mut journal, &args.key, &mut take).await?.is_some_and(|run| is_busy(&journal, &run)) {
                sleep(Duration::from_secs(1)).await;
            }
            seen = Session::default();
            continue;
        }
        if seen.ended {
            if restarts == args.max_restarts {
                return Err(format!(
                    "the job is still open after {}, {steps} done",
                    count(restarts as usize, "restart", "restarts")
                )
                .into());
            }
            sleep(Duration::from_secs(1 << restarts.min(6))).await;
            restarts += 1;
            say(&format!("the session ended, but not the job. Restart {restarts} of {}", args.max_restarts));
        }
        seen = Session::default();
        // `None`: another session was quicker, or the store is away.
        if let Some(status) = seen.run(&args, goal, options, &mut journal, take, stage).await? {
            say(&format!("claude ended ({status}){}", seen.usage));
        }
        take = false;
        if stage.over.load(Relaxed) {
            return Err("stopped".into());
        }
    }
}

impl Args {
    /// The goal, and the options for `claude`.
    fn goal(&self) -> Result<(&str, &[OsString])> {
        let (goal, options) = self.goal.split_first().ok_or("no goal")?;
        let goal = goal.to_str().ok_or("the goal is not UTF-8")?.trim();
        Ok((goal, options))
    }
}

/// All projects of a machine share a store, and a key is easily used twice. Then the result of one job must not pass for
/// that of the other, nor its recap reach a session with another goal.
fn is_same_job(journal: &Journal, run: &Run, goal: &str) -> Result<()> {
    let key = &run.key;
    if run.agent != AGENT {
        return Err(format!("`{key}` is a run of the agent `{}`, not a job", run.agent).into());
    }
    if let Some(folder) = journal.elsewhere(run) {
        let folder = folder.display();
        return Err(format!(
            "the job `{key}` belongs to the folder {folder}. To go on with it, run this there. For other work use \
             another key"
        )
        .into());
    }
    let plan = Plan::of(run);
    if !plan.is_goal(goal) {
        return Err(format!(
            "the job `{key}` has another goal. For other work use another key. To go on with this job, give its goal word \
             for word:\n{}",
            plan.goal
        )
        .into());
    }
    Ok(())
}

/// Starts the same command once more, in a process that outlives this one and whoever called it.
async fn detach(args: &Args, home: Option<&Home>) -> Result<ExitCode> {
    let files = Place::new(args.data.clone(), home)?.files();
    make_dir(&files)?;
    let log = files.join(format!("{}.log", stem(&args.key)));
    let out = File::options().create(true).append(true).mode(0o600).open(&log).map_err(files::at(&log))?;
    out.set_permissions(fs::Permissions::from_mode(0o600))?;
    let from = out.metadata()?.len() as usize;
    let mut child = Command::new(program()?)
        .args(std::env::args_os().skip(1))
        .env(DETACHED, "1")
        .stdin(Stdio::null())
        .stdout(out.try_clone()?)
        .stderr(out)
        .process_group(0)
        .spawn()?;
    // What is wrong from the start shows at once.
    if let Ok(status) = timeout(Duration::from_secs(2), child.wait()).await {
        eprint!("{}", String::from_utf8_lossy(fs::read(&log)?.get(from..).unwrap_or_default()));
        return Ok(status?.code().map_or(ExitCode::FAILURE, |code| ExitCode::from(code as u8)));
    }
    let id = child.id().unwrap_or_default();
    say(&format!("at work on `{}` in the background, as process {id}. It writes to {}", args.key, log.display()));
    Ok(ExitCode::SUCCESS)
}

/// The job as it is now. The store may be away for a while, as when a cluster has lost its majority or another process
/// that has the store open is stopped: then this asks until it is back, and `take` ends as with any wait.
async fn look(journal: &mut Journal, key: &str, take: &mut bool) -> Result<Option<Run>> {
    let mut told = false;
    loop {
        match journal.look(key).await {
            Err(No::Down(why)) if !told => {
                say(&format!("{why}. Trying again until it is back"));
                told = true;
            }
            Err(No::Down(_)) => {}
            job => return Ok(job?),
        }
        *take = false;
        sleep(Duration::from_secs(1)).await;
    }
}

/// Whether a session has the job. It outlives the `kin run` that started it.
fn is_busy(journal: &Journal, run: &Run) -> bool {
    matches!(run.status, RunStatus::Leased { .. }) || hook::at_work(&journal.store.files(), run).is_some()
}

/// When to ask again, on the clock that `now` is from. At the very minute a limit ends it may still refuse, so this is a
/// little later, but never more than six hours from now, because a limit can be lifted early and asking is cheap. If
/// nobody says when it ends, or that time has passed, each wait is longer than the last, up to an hour.
fn next_try(resets_at: Option<u64>, refusals: u32, now: Millis, minute: Millis) -> Millis {
    match resets_at.map(|seconds| seconds.saturating_mul(1000)).filter(|at| *at > now) {
        Some(at) => at.saturating_add(minute * 3 / 2).min(now + 360 * minute),
        None => now + minute * (5 << refusals.min(4)).min(60),
    }
}

/// Looks at the clock often, because it can be set, and the computer can sleep.
async fn until(time: Millis) {
    while let Some(left) = time.checked_sub(now()).filter(|left| *left > 0) {
        sleep(Duration::from_millis(left.min(20_000))).await;
    }
}

/// The name of the files of `kin run` for this job.
fn stem(key: &str) -> String {
    format!("run-{:08x}", crc32c(0, key.as_bytes()))
}

/// Two drivers of one job would take it from each other for ever.
fn lock(dir: &Path, key: &str) -> Result<File> {
    make_dir(dir)?;
    let path = dir.join(format!("{}.lock", stem(key)));
    let file = File::create(&path).map_err(files::at(&path))?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(TryLockError::WouldBlock) => Err(format!("another `kin run` is at work on `{key}`").into()),
        Err(TryLockError::Error(e)) => Err(e.into()),
    }
}

fn say(text: &str) {
    eprintln!("kin run: {text}");
}

/// What `claude` complains about, for whoever reads our own messages. `claude` does not write there itself: it would end
/// at the first word that nobody reads.
async fn pass_on(mut complaints: ChildStderr) {
    let mut some = [0; 4096];
    while let Ok(n @ 1..) = complaints.read(&mut some).await {
        let _ = std::io::stderr().write_all(&some[..n]);
    }
}

/// `rules`: what the session may call without asking. `recap`: what earlier sessions did, if there were any.
fn prompt(key: &str, goal: &str, rules: &[String], recap: Option<&str>) -> String {
    let allowed = if rules.is_empty() {
        String::new()
    } else {
        format!(
            " Allowed are calls that fit {}. Send such a command alone, and as the rule has it: another path to the program, or \
             an `echo` behind it, needs approval again.",
            rules.join(" or ")
        )
    };
    let mut text = format!(
        "{goal}\n\n---\nThis is the unattended job `{key}`. You do all of it that is not finished yet, also what the goal \
         leaves to a chat, to the background or to somebody who goes on alone: that is you. Nobody reads along or answers \
         questions. Your commands, file changes and MCP calls are journalled by themselves. If the goal wants a person's \
         approval, or the job has to wait, call job_wait. But if Claude Code refuses a call because it requires approval, \
         neither job_wait nor anybody can give you that permission while you run.{allowed} If you cannot do without a \
         call that is refused, end with JOB BLOCKED: and that call. {} If it cannot be reached, end with JOB FAILED: and \
         the reason.",
        hook::CLOSING
    );
    if let Some(recap) = recap {
        text.push_str(
            "\n\nAn earlier session worked on this job and ended before it was done. What it finished counts for the \
             goal: do not begin again, but go on from here.\n",
        );
        text.push_str(recap.trim_end());
    }
    text
}

/// The rules in these options for `claude` that allow calls. There may be more in its settings.
fn rules(options: &[OsString]) -> Vec<String> {
    const NAMES: [&str; 2] = ["--allowedTools", "--allowed-tools"];
    let mut rules = Vec::new();
    let mut is_rule = false;
    for option in options.iter().filter_map(|option| option.to_str()) {
        if option.starts_with('-') {
            is_rule = NAMES.contains(&option);
            let value = option.split_once('=').filter(|(name, _)| NAMES.contains(name));
            rules.extend(value.map(|(_, value)| format!("`{value}`")));
        } else if is_rule {
            rules.push(format!("`{option}`"));
        }
    }
    rules
}

/// The options for `claude` without `--settings`, and the settings with `ours` in them. Only the last `--settings`
/// counts, so there must be one.
fn with_settings(options: &[OsString], ours: Value) -> Result<(Vec<OsString>, Value)> {
    let mut rest = Vec::new();
    let mut theirs = None;
    let mut options = options.iter();
    while let Some(option) = options.next() {
        match option.to_str() {
            Some("--settings") => theirs = options.next().cloned(),
            Some(text) if text.starts_with("--settings=") => theirs = Some(text["--settings=".len()..].into()),
            _ => rest.push(option.clone()),
        }
    }
    let mut settings = match theirs {
        None => json!({}),
        Some(theirs) => {
            let text = theirs.to_str().ok_or("--settings is not UTF-8")?;
            let text = if text.trim_start().starts_with('{') { text.to_owned() } else { fs::read_to_string(text)? };
            serde_json::from_str(&text).map_err(|e| format!("--settings: {e}"))?
        }
    };
    let all = settings.as_object_mut().ok_or("--settings is not an object")?;
    let hooks = all.entry("hooks").or_insert_with(|| json!({})).as_object_mut().ok_or("their hooks are no object")?;
    for (event, own) in ours["hooks"].as_object().into_iter().flatten() {
        let on_event = hooks.entry(event).or_insert_with(|| json!([])).as_array_mut();
        on_event.ok_or("their hooks are no list")?.extend(own.as_array().into_iter().flatten().cloned());
    }
    Ok((rest, settings))
}

/// `claude` with the login it has, and nothing else that could pay.
fn claude(args: &Args, settings: &Path) -> Command {
    let mut command = Command::new(&args.claude);
    command.arg("--settings").arg(settings).stdout(Stdio::piped()).kill_on_drop(true);
    for name in hook::payers() {
        command.env_remove(name);
    }
    command.env_remove(DETACHED);
    command
}

/// `claude` as a session with these settings has it, for [`check_login`].
fn same_login(args: &Args, settings: &Path, options: &[OsString]) -> Command {
    let mut command = claude(args, settings);
    // They decide which settings count.
    for (n, option) in options.iter().enumerate() {
        match option.to_str() {
            Some("--setting-sources") => drop(command.args(options.iter().skip(n).take(2))),
            Some(text) if text.starts_with("--setting-sources=") => drop(command.arg(option)),
            _ => {}
        }
    }
    command
}

/// `Err` if this `claude` says that it would not use a subscription. Its settings can name a key or a cloud too. It
/// does not look into those of the project here, nor tell the token of a gateway from that of a subscription: the hook
/// does that. This makes no request. False: it did not say, and somebody else has to find out.
pub async fn check_login(mut command: Command) -> Result<bool> {
    command.args(["auth", "status"]).stdin(Stdio::null()).stderr(Stdio::null());
    // Another version may not know the command. Then the session itself has to tell.
    let Ok(Ok(out)) = timeout(Duration::from_secs(20), command.output()).await else { return Ok(false) };
    let Ok(login) = serde_json::from_slice::<Value>(&out.stdout) else { return Ok(false) };
    let provider = login["apiProvider"].as_str().unwrap_or("firstParty");
    let who = match login["authMethod"].as_str().unwrap_or_default() {
        _ if provider != "firstParty" => provider.to_owned(),
        "api_key" | "api_key_helper" => format!("an API key ({})", login["apiKeySource"].as_str().unwrap_or("unknown")),
        _ => return Ok(true),
    };
    Err(would_bill(&who))
}

fn would_bill(who: &str) -> crate::Error {
    format!(
        "{WOULD_BILL}{who} instead of your subscription. Remove that from its settings, or log in with `claude auth login`"
    )
    .into()
}

/// Version 4, which `claude --session-id` wants.
fn new_uuid() -> Result<String> {
    let (a, b) = (random()?, random()?);
    let (b, c) = (b >> 48 & 0x3fff | 0x8000, b & 0xffff_ffff_ffff);
    Ok(format!("{:08x}-{:04x}-4{:03x}-{b:04x}-{c:012x}", a >> 32, a >> 16 & 0xffff, a & 0xfff))
}

/// What one session of Claude Code told about itself.
#[derive(Default)]
struct Session {
    ended: bool,
    failed: bool,
    /// Its last words.
    text: String,
    /// The kind of the last failed request to the API.
    error: String,
    /// A plan limit refused a request; in seconds since 1970 when it resets.
    rejected: Option<Option<u64>>,
    usage: String,
    /// The hooks do run.
    proven: bool,
    /// Calls that were shown to the person, and those to `job_wait`, until they come back.
    shown: HashSet<String>,
    waits: HashSet<String>,
    /// What it said since it last asked for a wait.
    words: String,
    /// The last wait that the person was told of, by its step.
    told: Option<u32>,
}

impl Session {
    async fn run(
        &mut self,
        args: &Args,
        goal: &str,
        options: &[OsString],
        journal: &mut Journal,
        take: bool,
        stage: &Stage,
    ) -> Result<Option<ExitStatus>> {
        let id = new_uuid()?;
        let place = &journal.store.place;
        let files = SessionFiles::new(&place.files(), &id).ok_or("no session id")?;
        let mut own = vec!["--unattended".to_owned()];
        own.extend(args.scope.options());
        let (options, settings) = with_settings(options, hook::hooks(place, &own, &args.scope)?)?;
        // In a file, because everybody can read a command line, and there may be secrets in the settings.
        let settings = Settings::write(&files, &settings)?;
        check_login(same_login(args, &settings.0, &options)).await?;
        let [store, path] = place.options()?;
        let config = json!({ "mcpServers": { "kintsugi": {
            "command": program()?,
            "args": ["mcp", store, path, "--session", id],
            "alwaysLoad": true,
        }}});
        // The last look at who has the job is a while ago, but this does not take it from anybody.
        let (job, _, recap) = match journal.adopt(&args.key, Some(clip(goal, MAX_GOAL)), take).await {
            Err(No::Busy | No::Down(_) | No::Closed(_)) => return Ok(None),
            adopted => adopted?,
        };
        files.assign(job)?;
        let text = prompt(&args.key, goal, &rules(&options), recap.as_deref());
        let mut command = claude(args, &settings.0);
        command
            .args(["-p", "--output-format", "stream-json", "--verbose", "--allowedTools", "mcp__kintsugi"])
            .args(["--mcp-config", &config.to_string(), "--session-id", &id])
            .args(options)
            .env(RUN_SESSION, &id)
            .stdin(Stdio::piped())
            .stderr(Stdio::piped());
        let status: Result<ExitStatus> = async {
            let mut claude = command.spawn().map_err(|e| format!("cannot start {}: {e}", args.claude.display()))?;
            stage.claude.store(claude.id().unwrap_or(0), Relaxed);
            let complaints = tokio::spawn(pass_on(claude.stderr.take().ok_or("no messages")?));
            if let Some(mut stdin) = claude.stdin.take() {
                // If it is gone already, its exit status tells.
                let _ = stdin.write_all(text.as_bytes()).await;
            }
            let mut events = BufReader::new(claude.stdout.take().ok_or("no output")?).lines();
            while let Some(line) = events.next_line().await? {
                let Ok(event) = serde_json::from_str(&line) else { continue };
                self.hear(&event, &args.scope)?;
                self.prove(&event, &files)?;
                // A wait can be long, and the session stays open for some of it.
                if parts(&event).any(|p| self.waits.remove(p["tool_use_id"].as_str().unwrap_or_default())) {
                    // If the store is away, this is told after the session.
                    let run = journal.store.run(job.run).await.ok().flatten();
                    if let Some(run) = run.filter(|run| run.status == RunStatus::Waiting) {
                        self.tell_wait(&journal.store, &run);
                    }
                }
            }
            self.ended = true;
            let status = claude.wait().await?;
            // A process that it has left behind may keep this open.
            let _ = timeout(Duration::from_secs(1), complaints).await;
            Ok(status)
        }
        .await;
        stage.claude.store(0, Relaxed);
        // However it ended, `claude` is gone now, and the next one need not wait for its lease. If the job is closed or
        // was taken by another, there is nothing to let go of.
        journal.share(files.job(), job);
        let _ = journal.let_go(job).await;
        status.map(Some)
    }

    /// Says once what the job waits for.
    fn tell_wait(&mut self, store: &Store, run: &Run) {
        let Some(step) = open_step(run) else { return };
        if self.told.replace(step.seq) == Some(step.seq) {
            return;
        }
        match &step.state {
            StepState::AwaitingSignal { name, .. } => {
                say(&format!("waiting for a person. To approve: {}", store.place.signal_command(run.id, name)));
            }
            _ => say(&format!("waiting {}", in_words(remaining(run).unwrap_or(0)))),
        }
    }

    /// `Err` if the model has answered and no hook ran before. Then the job would go on with nothing to catch it.
    fn prove(&mut self, event: &Value, files: &SessionFiles) -> Result<()> {
        if self.proven || event["type"] != "assistant" {
            return Ok(());
        }
        if !files.process().exists() {
            return Err(
                "stopped: claude does not run the hooks that `kin run` gave it, so nothing would be journalled. \
                        Look for --bare, --safe-mode or `disableAllHooks`"
                    .into(),
            );
        }
        self.proven = true;
        Ok(())
    }

    /// `Err` if the session must not go on.
    fn hear(&mut self, event: &Value, scope: &Scope) -> Result<()> {
        match event["type"].as_str().unwrap_or_default() {
            "system" if event["subtype"] == "init" => {
                let source = event["apiKeySource"].as_str().unwrap_or("none");
                if source != "none" {
                    return Err(would_bill(&format!("an API key ({source})")));
                }
                let servers = event["mcp_servers"].as_array().into_iter().flatten();
                if servers.clone().any(|s| s["name"] == "kintsugi" && s["status"] == "failed") {
                    return Err("claude could not start `kin mcp`".into());
                }
            }
            "system" if event["subtype"] == "informational" => {
                let said = event["content"].as_str().unwrap_or_default();
                if let Some((_, own)) = said.split_once("kin hook: ") {
                    if let Some(who) = own.strip_prefix(WOULD_BILL) {
                        return Err(would_bill(who));
                    }
                    say(own);
                }
            }
            "rate_limit_event" => {
                let info = &event["rate_limit_info"];
                self.rejected = (info["status"] == "rejected").then(|| info["resetsAt"].as_u64());
            }
            "assistant" => {
                self.error = event["error"].as_str().unwrap_or_default().to_owned();
                if let Some(text) = parts(event).find_map(|p| p["text"].as_str()) {
                    self.words = text.trim().to_owned();
                }
                for part in parts(event).filter(|p| p["type"] == "tool_use") {
                    let tool = part["name"].as_str().unwrap_or_default();
                    let id = part["id"].as_str().unwrap_or_default();
                    if tool == JOB_WAIT {
                        self.waits.insert(id.to_owned());
                        self.say_words();
                    }
                    if scope.covers(tool, &part["input"]) {
                        self.shown.insert(id.to_owned());
                        let call = Call::new(tool, id, &part["input"], &[]);
                        say(&format!("  {tool} {}", clip(&call.what.replace('\n', " "), 100)));
                    }
                }
            }
            "user" => {
                for part in parts(event).filter(|p| p["type"] == "tool_result") {
                    if self.shown.remove(part["tool_use_id"].as_str().unwrap_or_default()) && part["is_error"] == true {
                        let why = hook::shown(&part["content"]).replace('\n', " ");
                        say(&format!("    did not work: {}", clip(&why, 200)));
                    }
                }
            }
            "result" => {
                self.failed = event["is_error"] == true;
                self.text = event["result"].as_str().unwrap_or_default().to_owned();
                let count = |name: &str| event["usage"][name].as_u64().unwrap_or(0);
                self.usage = format!(
                    ": {} turns, {} tokens in, {} written to the cache, {} read from it, {} out",
                    event["num_turns"].as_u64().unwrap_or(0),
                    count("input_tokens"),
                    count("cache_creation_input_tokens"),
                    count("cache_read_input_tokens"),
                    count("output_tokens"),
                );
            }
            _ => {}
        }
        Ok(())
    }

    /// What it says right before a wait is what the person has to know.
    fn say_words(&mut self) {
        let words = std::mem::take(&mut self.words);
        if !words.is_empty() {
            say(&format!("claude: {words}"));
        }
    }

    /// `Some` if a usage limit ended the session, with the time it resets if that is known.
    fn limit(&self) -> Option<Option<u64>> {
        let text = self.text.to_lowercase();
        // "You've hit your weekly limit · resets Mon 12:00am", and older forms.
        let says_so = (text.contains("hit your") && text.contains("limit")) || text.contains("usage limit reached");
        (self.failed && (says_so || self.rejected.is_some())).then(|| self.rejected.flatten())
    }

    /// Failures that another attempt will not mend.
    fn fatal(&self) -> Option<String> {
        if let Some(why) = hook::blocked(&self.text).filter(|_| !self.failed) {
            return Some(format!(
                "claude cannot go on without you: {why}. A permission is given after the goal, such as --allowedTools \
                 'Bash(npm publish *)'. Then run the same command again"
            ));
        }
        let hopeless =
            ["authentication_failed", "oauth_org_not_allowed", "account_on_hold", "billing_error", "model_not_found"];
        (self.failed && hopeless.contains(&self.error.as_str())).then(|| format!("claude: {}", self.text))
    }
}

/// The file with the settings of a session, for as long as this lives.
struct Settings(PathBuf);

impl Settings {
    fn write(files: &SessionFiles, settings: &Value) -> Result<Settings> {
        let path = files.settings();
        private_dir(path.parent().ok_or("no folder")?)?;
        File::options()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&path)?
            .write_all(settings.to_string().as_bytes())?;
        Ok(Settings(path))
    }
}

impl Drop for Settings {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

/// The content of a message.
fn parts(event: &Value) -> impl Iterator<Item = &Value> {
    event["message"]["content"].as_array().into_iter().flatten()
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL: Scope = Scope { tools: None, repeatable: Vec::new() };

    #[test]
    fn hooks_join_the_settings_that_are_there() {
        let ours = json!({ "hooks": { "Stop": [1], "PreToolUse": [2] } });
        let theirs = r#"{"model":"haiku","hooks":{"Stop":[0]}}"#;
        let options = |args: &[&str]| args.iter().map(OsString::from).collect::<Vec<_>>();
        for given in [options(&["--settings", theirs, "-c"]), options(&[&format!("--settings={theirs}"), "-c"])] {
            let (rest, settings) = with_settings(&given, ours.clone()).unwrap();
            assert_eq!(rest, options(&["-c"]));
            assert_eq!(settings, json!({ "model": "haiku", "hooks": { "Stop": [0, 1], "PreToolUse": [2] } }));
        }
        assert!(with_settings(&options(&["--settings", "[]"]), ours).is_err());
    }

    #[test]
    fn a_session_is_told_what_it_may_call() {
        let options = |args: &[&str]| args.iter().map(OsString::from).collect::<Vec<_>>();
        let given = options(&[
            "--model",
            "haiku",
            "--allowedTools",
            "Bash(./send *)",
            "Edit",
            "-c",
            "--allowed-tools=Read",
            "x",
        ]);
        assert_eq!(rules(&given), ["`Bash(./send *)`", "`Edit`", "`Read`"]);
        assert!(rules(&options(&["--model", "haiku", "--disallowedTools", "Bash"])).is_empty());

        let text = prompt("k", "Send it.", &rules(&given), None);
        assert!(
            text.starts_with("Send it.\n") && text.contains("Allowed are calls that fit `Bash(./send *)` or `Edit` or")
        );
        assert!(!prompt("k", "Send it.", &[], None).contains("Allowed"));
    }

    #[test]
    fn a_session_that_goes_on_alone_is_told_so() {
        let text = prompt("k", "Send two here, then let the job go on alone.", &[], None);
        assert!(
            text.contains("You do all of it that is not finished yet") && text.contains("goes on alone: that is you.")
        );
    }

    #[test]
    fn session_ids_are_what_claude_takes() {
        let id = new_uuid().unwrap();
        let parts: Vec<usize> = id.split('-').map(str::len).collect();
        assert_eq!(parts, [8, 4, 4, 4, 12]);
        assert!(id.as_bytes()[14] == b'4' && b"89ab".contains(&id.as_bytes()[19]), "{id}");
        assert!(SessionFiles::new(Path::new("/"), &id).is_some());
        assert!(SessionFiles::new(Path::new("/"), "../../etc/passwd").is_none());
    }

    fn session(events: &[Value]) -> Session {
        let mut session = Session::default();
        events.iter().for_each(|e| session.hear(e, &ALL).unwrap());
        session
    }

    fn result(is_error: bool, text: &str) -> Value {
        json!({ "type": "result", "is_error": is_error, "result": text })
    }

    #[test]
    fn a_usage_limit_is_told_from_other_failures() {
        let event =
            |status| json!({ "type": "rate_limit_event", "rate_limit_info": { "status": status, "resetsAt": 9 } });
        let weekly = "You've hit your weekly limit · resets Mon 12:00am";
        assert_eq!(session(&[event("rejected"), result(true, weekly)]).limit(), Some(Some(9)));
        assert_eq!(session(&[result(true, weekly)]).limit(), Some(None));
        assert_eq!(session(&[result(true, "Claude AI usage limit reached|1700000000")]).limit(), Some(None));

        let busy = "API Error: Server is temporarily limiting requests (not your usage limit)";
        assert_eq!(session(&[event("allowed"), result(true, busy)]).limit(), None);
        // Usage credits took over, and the session ended well.
        assert_eq!(session(&[event("rejected"), result(false, "done")]).limit(), None);
        // The job was about limits.
        assert_eq!(session(&[result(false, "I raised it: you've hit your limit no more")]).limit(), None);
    }

    #[test]
    fn waits_for_the_end_of_a_limit() {
        const MINUTE: Millis = 60_000;
        let now = 1_000 * MINUTE;
        // Two hours from now, and a little.
        assert_eq!(next_try(Some((now + 120 * MINUTE) / 1000), 3, now, MINUTE), now + 120 * MINUTE + 90_000);
        // Unknown, or refused again although it should be over.
        for resets_at in [None, Some(now / 1000), Some(9)] {
            let waits = [0, 1, 2, 3, 4, 50].map(|refusals| (next_try(resets_at, refusals, now, MINUTE) - now) / MINUTE);
            assert_eq!(waits, [5, 10, 20, 40, 60, 60]);
        }
        // A week from now, or nonsense.
        for resets_at in [now / 1000 + 7 * 86_400, u64::MAX] {
            assert_eq!(next_try(Some(resets_at), 0, now, MINUTE), now + 360 * MINUTE);
        }
    }

    #[test]
    fn an_api_key_stops_the_session_at_once() {
        let init = |source| json!({ "type": "system", "subtype": "init", "apiKeySource": source });
        assert!(Session::default().hear(&init("none"), &ALL).is_ok());
        for source in ["ANTHROPIC_API_KEY", "apiKeyHelper", "/login managed key"] {
            assert!(Session::default().hear(&init(source), &ALL).unwrap_err().to_string().contains(source));
        }
    }

    #[test]
    fn a_missing_login_is_not_worth_a_restart() {
        let refused = json!({ "type": "assistant", "error": "authentication_failed", "message": { "content": [] } });
        assert!(session(&[refused.clone(), result(true, "Please run /login")]).fatal().is_some());
        let went_on = json!({ "type": "assistant", "message": { "content": [] } });
        assert!(session(&[refused, went_on, result(true, "crashed")]).fatal().is_none());
    }
}
