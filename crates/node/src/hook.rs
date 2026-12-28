//! `kin hook`: what Claude Code runs before and after every tool call, so that a job is journalled without a word
//! from the model.
//!
//! | event | what happens |
//! |---|---|
//! | `PreToolUse` | the intent goes to the journal; a call that may be a blind repetition is held back once |
//! | `PostToolUse`, `PostToolUseFailure` | the outcome |
//! | `PostToolBatch` | the outcome of calls that ended without either: a permission refused, an abort |
//! | `SessionStart` | a recap of the job goes into the context |
//! | `UserPromptSubmit` | the prompts are kept until the next action: then they are the goal, or join the journal |
//! | `Stop` | the job is closed if the model said that it is done |
//!
//! In a session of a person, the first action starts the job, not the first prompt: a question is no job, and what was
//! asked until then is the goal. Nor does the person have to stop there: if they ask for more after the model said that
//! the job is done, it goes on. Only when anybody else looks at such a job, it is closed.
//!
//! A session of `kin run` has hooks of its own. Those that the project may have for every session leave it alone.
//!
//! Each call is a process of its own that lives for a few milliseconds. What ties them together is a file with the
//! name of the session: it says which job the session has, and under which epoch.
//!
//! The journal must never be the reason why a session stands still. So a store that does not answer within
//! `PATIENCE` is left alone for a while, the calls go on without a journal, and the person is told once. There is
//! one exception, and it is the point of the whole thing: a session whose job was taken over by another is stopped.
use crate::cluster::{vitality, Home};
use crate::crc::crc32c;
use crate::local::{ctrl_z, own_folder, private_dir};
use crate::mcp::effects::{ends_of, Call, BACKGROUND, UNKNOWN};
use crate::mcp::journal::{check_name, clip, Handle, Journal, No, Plan, MAX_GOAL};
use crate::mcp::store::{Place, Store};
use kintsugi_core::engine::Run;
use serde_json::{json, Value};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write as _};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::OnceLock;
use std::time::Duration;
use tokio::time::{sleep, timeout};

/// The tools with effects. All MCP tools count too.
const TOOLS: [&str; 5] = ["Bash", "PowerShell", "Write", "Edit", "NotebookEdit"];
const MCP_TOOLS: &str = "mcp__";
/// Tools without effects of their own, which a batch may bring along.
const HARMLESS_TOOLS: [&str; 9] =
    ["Read", "Glob", "Grep", "WebFetch", "WebSearch", "ToolSearch", "Agent", "Task", "TodoWrite"];
/// The tools of `kin mcp` are the journal.
const OWN_TOOLS: &str = "mcp__kintsugi__";
const JOB_OPEN: &str = "mcp__kintsugi__job_open";
pub const JOB_WAIT: &str = "mcp__kintsugi__job_wait";
/// Commands that may run any number of times, so they are neither journalled nor held back.
const HARMLESS: [&str; 63] = [
    "basename", "cat", "cd", "cmp", "cut", "date", "df", "diff", "dirname", "du", "echo", "egrep", "false", "fgrep",
    "file", "grep", "head", "jq", "ls", "md5sum", "printf", "ps", "pwd", "readlink", "realpath", "rg", "sha256sum",
    "sleep", "stat", "tail", "test", "[", "tr", "tree", "true", "type", "uname", "uniq", "wc", "which", "whoami",
    "git status", "git diff", "git log", "git show", "git blame", "git rev-parse", "git ls-files", "git describe",
    "cargo build", "cargo check", "cargo clippy", "cargo test", "cargo tree", "go build", "go test", "go vet",
    "npm test", "npm run build", "npm run lint", "npm run test", "pytest", "tsc",
];

/// Options that make a command from the list above write a file, change something or start another program: single
/// letters, the letters whose argument may follow at once, and the beginnings of words. `uniq` does it without an option,
/// since its second file is the output, and `date` with a time.
const HARMFUL: [(&str, &str, &str, &[&str]); 10] = [
    ("git", "", "", &["--ou", "--ext-", "--textc"]),
    ("tree", "oR", "", &["--output"]),
    ("rg", "", "", &["--pre", "--hostname-bin"]),
    ("date", "s", "dfrI", &["--s"]),
    ("file", "C", "efFmP", &["--co"]),
    ("cargo", "", "", &["--fix", "--config", "--target-dir", "--artifact-dir", "--out-dir", "--logfile"]),
    ("go", "", "", &[
        "-exec", "-toolexec", "-vettool", "-fix", "-ldflags", "-gccgoflags", "-o", "-trace", "-coverprofile", "-cpuprofile",
        "-memprofile", "-blockprofile", "-mutexprofile",
    ]),
    ("npm", "", "", &["--fix", "--script-shell", "--node-options"]),
    ("pytest", "p", "ckmnorW", &["--basetemp", "--junit", "--pastebin", "--log-file", "--debug"]),
    ("tsc", "", "", &["--out", "--generate"]),
];

/// How long the store may take, and how long it is left alone after that. A cluster that has lost its leader has
/// another after a second or two.
const PATIENCE: Duration = Duration::from_secs(2);
const PATIENCE_CLUSTER: Duration = Duration::from_secs(5);
const PATIENCE_AGAIN: Duration = Duration::from_millis(300);
const LEAVE_ALONE: Duration = Duration::from_secs(30);

const MAX_EVENT: u64 = 64 << 20;
const MAX_OUTCOME: usize = 500;
/// The files of a session are of no use to anybody after this.
const FORGET_SESSION: Duration = Duration::from_secs(60 * 86_400);
/// A session that did not begin within this time never will.
const STILLBORN: Duration = Duration::from_secs(3600);
/// In the environment of every session of `kin run`: its id.
pub const RUN_SESSION: &str = "KIN_RUN_SESSION";

#[derive(clap::Args, Clone, Debug)]
pub struct Scope {
    /// Which tools to journal, as a regular expression [default: Bash, PowerShell, Write, Edit, NotebookEdit and all
    /// MCP tools]
    #[arg(long, value_name = "REGEX")]
    pub tools: Option<String>,
    /// A command that may run any number of times, such as "make test". It is not journalled. Can be repeated
    #[arg(long, value_name = "COMMAND")]
    pub repeatable: Vec<String>,
}

impl Scope {
    /// The matcher of the hooks: a regular expression of JavaScript. They need to see `job_open` in any case.
    fn matcher(&self) -> String {
        let all = || format!("{}|{MCP_TOOLS}.*", TOOLS.join("|"));
        format!("^({}|{JOB_OPEN})$", self.tools.clone().unwrap_or_else(all))
    }

    /// Whether the hooks journal this call, as far as that can be told: what a person chose to journal, only
    /// JavaScript knows.
    pub fn covers(&self, tool: &str, input: &Value) -> bool {
        let chosen = match &self.tools {
            Some(regex) => !HARMLESS_TOOLS.contains(&tool) || regex.contains(tool),
            None => TOOLS.contains(&tool) || tool.starts_with(MCP_TOOLS),
        };
        chosen && self.is_effect(tool, input)
    }

    /// Whether a call that came through the matcher belongs in the journal.
    fn is_effect(&self, tool: &str, input: &Value) -> bool {
        match tool {
            "Bash" => !input["command"].as_str().is_some_and(|command| is_harmless(command, &self.repeatable)),
            _ if tool.is_empty() || tool.starts_with(OWN_TOOLS) => false,
            _ => self.tools.is_some() || !HARMLESS_TOOLS.contains(&tool),
        }
    }

    /// The same as options of `kin hook`. What is chosen may begin with a dash.
    pub fn options(&self) -> Vec<String> {
        let tools = self.tools.iter().map(|regex| format!("--tools={regex}"));
        tools.chain(self.repeatable.iter().map(|command| format!("--repeatable={command}"))).collect()
    }
}

#[derive(clap::Args, Debug)]
pub struct Args {
    /// The job that the sessions with this hook work on, one at a time
    #[arg(long)]
    pub key: Option<String>,
    /// Folder of the local store [default: ~/.local/share/kintsugi]
    #[arg(long)]
    pub data: Option<PathBuf>,
    #[command(flatten)]
    pub scope: Scope,
    /// Print the settings that make a session use this hook: claude --settings "$(kin hook --key K --settings)"
    #[arg(long)]
    pub settings: bool,
    /// Set by `kin run`, which gives the session its job and expects it to say when the job is done
    #[arg(long, hide = true)]
    pub unattended: bool,
}

/// The files in the data folder that belong to one session of Claude Code and one of its jobs.
pub struct SessionFiles {
    dir: PathBuf,
    /// The id of the session, and what stands for the key unless `kin run` began it. A session can have hooks for two keys,
    /// from the settings of its project and from its own.
    id: String,
}

impl SessionFiles {
    /// In the folder that the place has for files. `None` if this cannot be the id of a session.
    pub fn new(files: &Path, id: &str) -> Option<SessionFiles> {
        let fine = (1..=100).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-');
        fine.then(|| SessionFiles { dir: files.join("sessions"), id: id.to_owned() })
    }

    fn with_key(files: &Path, id: &str, key: &str) -> Option<SessionFiles> {
        let mut files = SessionFiles::new(files, id)?;
        files.id += &format!("-{:08x}", crc32c(0, key.as_bytes()));
        Some(files)
    }

    /// Says which job the session has.
    pub fn job(&self) -> PathBuf {
        self.dir.join(&self.id)
    }

    /// The settings that `kin run` gives to `claude`.
    pub fn settings(&self) -> PathBuf {
        self.dir.join(format!("{}{SETTINGS}", self.id))
    }

    /// What the person asked for since the last action.
    fn goal(&self) -> PathBuf {
        self.dir.join(format!("{}.goal", self.id))
    }

    fn add_to_goal(&self, prompt: &str) -> io::Result<()> {
        private_dir(&self.dir)?;
        let mut file = File::options().create(true).append(true).open(self.goal())?;
        file.write_all(format!("{}\n", prompt.trim()).as_bytes())
    }

    /// Exists as soon as the hooks run. Says which process the session is: its number, and when it began.
    pub fn process(&self) -> PathBuf {
        self.dir.join(format!("{}.process", self.id))
    }

    /// Claude Code starts its hooks itself, so it is the parent of this process.
    fn note_process(&self) -> io::Result<()> {
        private_dir(&self.dir)?;
        let pid = std::os::unix::process::parent_id();
        fs::write(self.process(), format!("{pid} {}", vitality(pid).map_or(0, |v| v.born)))
    }

    /// Exists once the person knows that this session is not journalled, or no longer.
    fn off(&self) -> PathBuf {
        self.dir.join(format!("{}.off", self.id))
    }

    pub fn assign(&self, job: Handle) -> io::Result<()> {
        private_dir(&self.dir)?;
        for entry in fs::read_dir(&self.dir)?.flatten() {
            let path = entry.path();
            let age = entry.metadata().and_then(|m| m.modified()).ok().and_then(|at| at.elapsed().ok());
            let older = |than: Duration| age.is_some_and(|age| age > than);
            // The settings may hold secrets, and a `kin run` that was killed leaves them behind.
            let settings = path.file_name().and_then(|name| name.to_str()?.strip_suffix(SETTINGS));
            let orphan = settings.is_some_and(|id| {
                let process = self.dir.join(format!("{id}.process"));
                if process.exists() { process_in(&process).is_none() } else { older(STILLBORN) }
            });
            if orphan || older(FORGET_SESSION) {
                let _ = fs::remove_file(path);
            }
        }
        Journal::write_share(&self.job(), job, job.epoch)
    }

    /// Two calls of one session that begin at once must not take the same place in the journal.
    async fn lock(&self) -> io::Result<File> {
        private_dir(&self.dir)?;
        let file = File::create(self.dir.join(format!("{}.lock", self.id)))?;
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(file),
                Err(fs::TryLockError::WouldBlock) => sleep(Duration::from_millis(1)).await,
                Err(fs::TryLockError::Error(e)) => return Err(e),
            }
        }
    }

    /// How a call ended that the journal could not be told of. Its disk may be full, so this is elsewhere if possible.
    /// If that disk is full too, there is a file without all of its text, which at least says that nobody knows.
    fn lost(&self, call: &str) -> PathBuf {
        let name = format!("kin-hook-{}.{:08x}.lost", self.id, crc32c(0, call.as_bytes()));
        own_folder().unwrap_or(self.dir.clone()).join(name)
    }

    /// All that can be read of these files.
    fn read_lost(&self) -> Vec<End> {
        let beginning = format!("kin-hook-{}.", self.id);
        let files = fs::read_dir(own_folder().unwrap_or(self.dir.clone())).into_iter().flatten().flatten();
        let ours = files.filter(|file| {
            let name = file.file_name();
            name.to_str().is_some_and(|name| name.starts_with(&beginning) && name.ends_with(".lost"))
        });
        ours.filter_map(|file| serde_json::from_slice(&fs::read(file.path()).ok()?).ok()).collect()
    }

    /// Exists from the moment a call is held back until the message it came in is dealt with. The main conversation
    /// and every subagent have messages of their own.
    fn held(&self, agent: &str) -> PathBuf {
        self.dir.join(format!("{}.{:08x}.held", self.id, crc32c(0, agent.as_bytes())))
    }

    /// Exists while the store is away. Not in the data folder, which may be what is away. Whoever can make this file
    /// switches the journal off, and everybody can read the id of the session. So without a folder of our own there is
    /// none.
    fn away(&self) -> Option<PathBuf> {
        Some(own_folder()?.join(format!("kin-hook-{}.away", self.id)))
    }
}

/// The number of a call, and how it came out.
type End = (String, Result<String, String>);

const SETTINGS: &str = ".settings.json";

/// The process that a file of [`SessionFiles::process`] names, if it still runs.
fn process_in(file: &Path) -> Option<u32> {
    let text = fs::read_to_string(file).ok()?;
    let (pid, born) = text.split_once(' ')?;
    let pid = pid.parse().ok()?;
    vitality(pid).filter(|v| v.born.to_string() == born).map(|_| pid)
}

/// The process of a session on this machine that has this job and still runs. Its lease may have run out: without `kin
/// mcp` nobody renews that while a command takes long.
pub fn at_work(files: &Path, run: &Run) -> Option<u32> {
    let sessions = fs::read_dir(files.join("sessions")).ok()?.flatten().map(|entry| entry.path());
    let has_it = |file: &Path| Journal::read_share(file).is_ok_and(|(job, epoch)| (job.run, epoch) == (run.id, run.epoch));
    sessions.filter(|f| f.extension().is_none() && has_it(f)).find_map(|f| process_in(&f.with_extension("process")))
}

/// This very program, as it was named when it began. If it is replaced meanwhile, the system calls it "deleted", but there
/// is a new one in its place.
pub fn program() -> crate::Result<&'static str> {
    static PATH: OnceLock<Option<String>> = OnceLock::new();
    let find = || std::env::current_exe().ok()?.to_str().map(str::to_owned);
    Ok(PATH.get_or_init(find).as_deref().ok_or("the path of kin is not known, or not UTF-8")?)
}

/// Whether this variable makes Claude Code bill somebody by the token, or send its login elsewhere, instead of using
/// the subscription. A name that is not known here counts too, since it may be that of a new cloud.
fn bills(name: &str, value: &str) -> bool {
    let is_set = !["", "0", "false"].contains(&value);
    let is_free = name.contains("MODEL") || FREE.contains(&name) || CLOUDS.iter().any(|begin| name.starts_with(begin));
    is_set && !is_free && PAYERS.iter().any(|begin| name.starts_with(begin))
}

/// The beginnings of the names that count, and the names among them that cost nothing.
const PAYERS: [&str; 3] = ["ANTHROPIC_", "CLAUDE_CODE_USE_", "CLAUDE_CODE_API_KEY_FILE"];
const FREE: [&str; 4] =
    ["ANTHROPIC_LOG", "ANTHROPIC_BETAS", "CLAUDE_CODE_USE_POWERSHELL_TOOL", "CLAUDE_CODE_USE_COWORK_PLUGINS"];
/// Projects, addresses and keys of the clouds. Claude Code uses none of them until a `CLAUDE_CODE_USE_` names the cloud.
const CLOUDS: [&str; 5] = [
    "ANTHROPIC_AWS_",
    "ANTHROPIC_BEDROCK_",
    "ANTHROPIC_FOUNDRY_",
    "ANTHROPIC_GOOGLE_CLOUD_",
    "ANTHROPIC_VERTEX_",
];

/// The variables of this process that `claude` must not get. Others may not be UTF-8.
pub fn payers() -> impl Iterator<Item = String> {
    let all = std::env::vars_os().filter_map(|(name, value)| Some((name.into_string().ok()?, value)));
    all.filter(|(name, value)| bills(name, &value.to_string_lossy())).map(|(name, _)| name)
}

/// What a hook says before the first request if that would not go to the subscription, and what `kin run` hears then.
pub const WOULD_BILL: &str = "claude would bill ";

/// Reads one event from stdin and answers on stdout. Never fails: Claude Code would show every failure.
pub async fn run(args: Args, home: Option<&Home>) -> ExitCode {
    let Ok(place) = Place::new(args.data.clone(), home) else { return ExitCode::SUCCESS };
    let _caught = ctrl_z();
    if args.settings {
        return match settings(&args, &place) {
            Ok(settings) => {
                println!("{settings}");
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("kin hook: {e}");
                ExitCode::FAILURE
            }
        };
    }
    let mut text = Vec::new();
    let event: Value = match io::stdin().take(MAX_EVENT).read_to_end(&mut text).map(|_| serde_json::from_slice(&text)) {
        Ok(Ok(event)) => event,
        _ => {
            eprintln!("kin hook: Claude Code runs this, with an event on stdin. See docs/CLAUDE-CODE.md");
            return ExitCode::FAILURE;
        }
    };
    if let Some(said) = answer(&args, &place, &event).await {
        println!("{said}");
    }
    // Not by returning: the runtime would wait for a disk that hangs.
    std::process::exit(0)
}

/// What a session needs in its settings to use this hook.
fn settings(args: &Args, place: &Place) -> crate::Result<Value> {
    let key = args.key.as_deref().ok_or("--key is missing: it names the job")?;
    check_name("--key", key)?;
    let mut own = vec![format!("--key={key}")];
    own.extend(args.scope.options());
    hooks(place, &own, &args.scope)
}

/// `{"hooks": ..}` with this very program as the command.
pub fn hooks(place: &Place, own: &[String], scope: &Scope) -> crate::Result<Value> {
    let mut line = vec!["hook".to_owned()];
    line.extend(place.options()?);
    line.extend_from_slice(own);
    // The timeout is for a machine that is stuck. The hook itself gives up much earlier.
    let command = json!({
        "type": "command",
        "command": program()?,
        "args": line,
        "timeout": 10,
    });
    let on_tools = json!([{ "matcher": scope.matcher(), "hooks": [command] }]);
    let always = json!([{ "hooks": [command] }]);
    Ok(json!({ "hooks": {
        "SessionStart": always,
        "UserPromptSubmit": always,
        "PreToolUse": on_tools,
        "PostToolUse": on_tools,
        "PostToolUseFailure": on_tools,
        "PostToolBatch": always,
        "Stop": always,
    }}))
}

async fn answer(args: &Args, place: &Place, event: &Value) -> Option<Value> {
    let text = |name: &str| event[name].as_str().unwrap_or_default();
    let (name, id) = (text("hook_event_name"), text("session_id"));
    if !args.unattended && std::env::var(RUN_SESSION).is_ok_and(|theirs| theirs == id) {
        return None;
    }
    let files = match &args.key {
        Some(key) if !args.unattended => SessionFiles::with_key(&place.files(), id, key),
        _ => SessionFiles::new(&place.files(), id),
    }?;
    let hook = Hook { args, place, event, files };
    if !name.contains("ToolUse") {
        let _ = fs::remove_file(hook.held());
    }
    if name == "SessionStart" || name == "UserPromptSubmit" {
        // If this fails, so does the journal, and that is told below.
        let _ = hook.files.note_process();
    }
    if args.unattended && name == "UserPromptSubmit" {
        // `kin run` has taken these out of the environment, so they are from some settings, whichever they are.
        let payer = payers().next()?;
        return Some(stop(name, &format!("kin hook: {WOULD_BILL}{payer}")));
    }
    // Most calls are none of our business, and those must not even open the store.
    let concerns = match name {
        "PreToolUse" => hook.concerns(event) || hook.opens_own_job(),
        "PostToolUse" | "PostToolUseFailure" => hook.concerns(event),
        "PostToolBatch" => event["tool_calls"].as_array().is_some_and(|calls| calls.iter().any(|c| hook.concerns(c))),
        "SessionStart" => !args.unattended || text("source") == "compact",
        "UserPromptSubmit" => true,
        "Stop" => true,
        _ => false,
    };
    if !concerns {
        return None;
    }
    if name == "SessionStart" {
        let _ = fs::remove_file(hook.files.off());
    } else if hook.files.off().exists() {
        return None;
    }
    if name == "UserPromptSubmit" {
        let _ = hook.files.add_to_goal(text("prompt"));
        if hook.files.job().exists() {
            return None;
        }
    }

    let marker = hook.files.away();
    let away = marker.as_ref().and_then(|marker| fs::metadata(marker).and_then(|m| m.modified()).ok());
    if away.is_some_and(|since| since.elapsed().is_ok_and(|age| age < LEAVE_ALONE)) {
        hook.keep_end();
        return None;
    }
    let patience = match place {
        _ if away.is_some() => PATIENCE_AGAIN,
        Place::Folder(_) => PATIENCE,
        Place::Cluster(_) => PATIENCE_CLUSTER,
    };
    let done = timeout(patience, hook.handle()).await;
    let why = match done.unwrap_or_else(|_| Err(No::Down(format!("no answer within {patience:?}")))) {
        Ok(said) => {
            if away.is_some() && marker.is_some_and(|marker| fs::remove_file(marker).is_ok()) && said.is_none() {
                return Some(json!({ "systemMessage": "kin hook: the journal is back" }));
            }
            return said;
        }
        Err(No::Down(why)) => why,
        Err(No::Taken | No::Lapsed) => {
            return Some(stop(
                name,
                "Another session has taken over this job. Whatever this one still does may be done twice, so it ends \
                 here.",
            ))
        }
        // The person goes on with something else in a session that has done its job, or began with the wrong key.
        Err(No::Closed(_)) if !args.unattended => return hook.turn_off("is closed"),
        Err(No::Elsewhere(folder)) if !args.unattended => return hook.turn_off(&format!("belongs to {folder}")),
        Err(No::Closed(why) | No::Elsewhere(why) | No::Waiting(why)) => return Some(stop(name, &why)),
        Err(No::Refused(why)) => why,
        Err(why @ No::Busy) => why.to_string(),
    };
    hook.keep_end();
    // Creating it is what decides who says so. If it cannot be created, everybody does.
    let marked = marker.as_ref().map(|marker| (marker, OpenOptions::new().write(true).create_new(true).open(marker)));
    let again = match marked {
        Some((_, Ok(_))) => format!("every {} s", LEAVE_ALONE.as_secs()),
        Some((marker, Err(e))) if e.kind() == io::ErrorKind::AlreadyExists => {
            let _ = File::create(marker);
            return None;
        }
        _ => "at every action".to_owned(),
    };
    Some(json!({ "systemMessage": format!(
        "kin hook: the journal does not work, and this session goes on without it: {why}. What it does meanwhile will be \
         missing from the recap. Tried again {again}"
    )}))
}

/// Ends the turn, and refuses the call if there is one.
fn stop(event: &str, why: &str) -> Value {
    let mut said = json!({ "continue": false, "stopReason": why });
    if event == "PreToolUse" {
        said["hookSpecificOutput"] = refusal(why);
    }
    said
}

fn refusal(why: &str) -> Value {
    json!({ "hookEventName": "PreToolUse", "permissionDecision": "deny", "permissionDecisionReason": why })
}

struct Hook<'a> {
    args: &'a Args,
    place: &'a Place,
    event: &'a Value,
    files: SessionFiles,
}

impl Hook<'_> {
    /// `call` has the name and the input of a tool, as events do and the parts of a batch.
    fn concerns(&self, call: &Value) -> bool {
        let tool = call["tool_name"].as_str().unwrap_or_default();
        self.args.scope.is_effect(tool, &call["tool_input"])
    }

    /// Whether the model is about to open the very job that the hooks journal, with the tools of `kin mcp`.
    fn opens_own_job(&self) -> bool {
        self.event["tool_name"] == JOB_OPEN
            && self.args.key.as_deref().is_some_and(|key| self.event["tool_input"]["key"] == key)
    }

    /// Nothing of this session is journalled from now on. Says so once.
    fn turn_off(&self, why: &str) -> Option<Value> {
        let key = self.args.key.as_deref().unwrap_or_default();
        OpenOptions::new().write(true).create_new(true).open(self.files.off()).ok()?;
        Some(json!({ "systemMessage": format!(
            "kin hook: the job `{key}` {why}, so what this session does is not journalled. For other work start a session \
             with another key"
        )}))
    }

    fn held(&self) -> PathBuf {
        self.files.held(self.event["agent_id"].as_str().unwrap_or_default())
    }

    async fn handle(&self) -> Result<Option<Value>, No> {
        let event = |name: &str| self.event[name].as_str().unwrap_or_default();
        let mut journal = Journal::new(Store::open(self.place.clone()).map_err(|e| No::Down(e.to_string()))?);
        // The folder of the project, wherever in it the session is right now.
        let project = std::env::var_os("CLAUDE_PROJECT_DIR").unwrap_or_else(|| event("cwd").into());
        journal.folder = Some(project.into());
        match event("hook_event_name") {
            "PreToolUse" => {
                let _alone = self.files.lock().await.map_err(|e| No::Down(e.to_string()))?;
                let (job, recap) = self.job(&mut journal).await?;
                let held = if self.opens_own_job() {
                    // That would fence this very session off from its job.
                    Some(format!(
                        "This session has the job already, under the handle {job}, and its commands, file changes and MCP \
                         calls are journalled by themselves. So it needs no job_open and no steps. job_wait takes this \
                         handle. {CLOSING}"
                    ))
                } else {
                    let call = Call::new(event("tool_name"), event("tool_use_id"), &self.event["tool_input"]);
                    let held = journal.before(job, &call, self.held().exists()).await?;
                    if held.is_some() {
                        // Without this file the next call may run. But this one must not, even if the disk is full.
                        let _ = File::create(self.held());
                    }
                    held
                };
                let mut said = held.map(|why| json!({ "hookSpecificOutput": refusal(&why) }));
                if let Some(recap) = recap {
                    let said = said.get_or_insert_with(|| {
                        json!({ "hookSpecificOutput": { "hookEventName": "PreToolUse" } })
                    });
                    said["hookSpecificOutput"]["additionalContext"] = recap.into();
                }
                Ok(said)
            }
            "PostToolUse" | "PostToolUseFailure" => {
                self.record(&mut journal, &[self.end()]).await
            }
            "PostToolBatch" => {
                let calls = self.event["tool_calls"].as_array().into_iter().flatten().filter(|c| self.concerns(c));
                let left = calls.map(|c| {
                    let id = c["tool_use_id"].as_str().unwrap_or_default();
                    let why = match self.files.lost(id).exists() {
                        true => UNKNOWN.to_owned(),
                        false => format!("did not finish: {}", shown(&c["tool_response"])),
                    };
                    (id.to_owned(), Err(why))
                });
                // The event does not say which of them succeeded, so what is known of them comes first.
                let mut ends = self.files.read_lost();
                ends.extend(left);
                self.record(&mut journal, &ends).await?;
                self.forget_lost(&ends);
                Ok(None)
            }
            "SessionStart" if event("source") == "compact" => {
                let Ok((job, _)) = Journal::read_share(&self.files.job()) else { return Ok(None) };
                journal.share(self.files.job(), job);
                let (run, recap) = journal.remind(job).await?;
                Ok(Some(context("SessionStart", &resumed(&run, &recap))))
            }
            name @ ("SessionStart" | "UserPromptSubmit") => match self.adopt(&mut journal, None).await {
                Ok((_, recap)) => Ok(recap.map(|text| context(name, &text))),
                // There is no such job yet.
                Err(No::Refused(_)) if name == "SessionStart" => Ok(None),
                Err(No::Refused(_)) => {
                    let asked = fs::read_to_string(self.files.goal()).unwrap_or_default();
                    let first = asked.trim() == event("prompt").trim();
                    let text = format!(
                        "Commands, file changes and MCP calls of this session are journalled as a durable job. {CLOSING} \
                         {NOT_YET}"
                    );
                    Ok(first.then(|| context(name, &text)))
                }
                Err(other) => Err(other),
            },
            "Stop" => self.close(&mut journal).await,
            _ => Ok(None),
        }
    }

    /// The job of this session, which knows from now on what the person asked for. A session that has none takes the one it
    /// is meant for, and is told about it.
    async fn job(&self, journal: &mut Journal) -> Result<(Handle, Option<String>), No> {
        let goal = fs::read_to_string(self.files.goal()).unwrap_or_default();
        let asked = Some(goal.trim()).filter(|goal| !goal.is_empty());
        let (job, recap, is_new) = if let Ok((job, _)) = Journal::read_share(&self.files.job()) {
            journal.share(self.files.job(), job);
            (job, None, false)
        } else if self.args.unattended {
            return Err(No::Down("this session has no job".to_owned()));
        } else {
            let unknown = "(not known: the hook began in the middle of a session)";
            let (job, recap) = self.adopt(journal, Some(asked.unwrap_or(unknown))).await?;
            let is_new = recap.is_none();
            (job, recap, is_new)
        };
        if let Some(asked) = asked {
            if !is_new {
                journal.asked(job, asked).await?;
            }
            let _ = fs::remove_file(self.files.goal());
        }
        Ok((job, recap))
    }

    async fn adopt(&self, journal: &mut Journal, goal: Option<&str>) -> Result<(Handle, Option<String>), No> {
        let key = self.args.key.as_deref().ok_or("the hook has no --key")?;
        // A session that goes on, with `claude --continue`, knows its own job from that of a stranger.
        if let Ok((job, _)) = Journal::read_share(&self.files.job()) {
            journal.share(self.files.job(), job);
            self.bring_lost(journal, job).await?;
            // Taking the job makes the handle in this file an old one. So first see whether there is room for another.
            let draft = Journal::draft_share(&self.files.job(), std::process::id().into(), job, job.epoch);
            let room = draft.and_then(fs::remove_file);
            room.map_err(|e| No::Down(e.to_string()))?;
        }
        let (job, run, recap) = journal.adopt(key, goal.map(|g| ends_of(g, MAX_GOAL - 100)), true).await?;
        self.files.assign(job).map_err(|e| No::Down(e.to_string()))?;
        journal.share(self.files.job(), job);
        Ok((job, recap.map(|recap| format!("{}\n{CLOSING} {NOT_YET}", resumed(&run, &recap)))))
    }

    /// How the call of this event came out.
    fn end(&self) -> End {
        (self.event["tool_use_id"].as_str().unwrap_or_default().to_owned(), outcome(self.event))
    }

    /// If this event is the end of a call and the journal cannot be told, a later event tells it.
    fn keep_end(&self) {
        if ["PostToolUse", "PostToolUseFailure"].map(Value::from).contains(&self.event["hook_event_name"]) {
            let end = self.end();
            let _ = fs::write(self.files.lost(&end.0), json!(end).to_string());
        }
    }

    /// Before the open actions of the job are given up as unknown.
    async fn bring_lost(&self, journal: &mut Journal, job: Handle) -> Result<(), No> {
        let ends = self.files.read_lost();
        if ends.is_empty() {
            return Ok(());
        }
        match journal.after(job, &ends).await {
            Err(why @ No::Down(_)) => Err(why),
            // Told, or the job is not ours any more.
            _ => {
                self.forget_lost(&ends);
                Ok(())
            }
        }
    }

    fn forget_lost(&self, ends: &[End]) {
        ends.iter().for_each(|(id, _)| drop(fs::remove_file(self.files.lost(id))));
    }

    async fn record(&self, journal: &mut Journal, outcomes: &[End]) -> Result<Option<Value>, No> {
        // No job: the session began before there was a hook, or the store was away.
        let Ok((job, _)) = Journal::read_share(&self.files.job()) else { return Ok(None) };
        journal.share(self.files.job(), job);
        journal.after(job, outcomes).await.map(|()| None)
    }

    async fn close(&self, journal: &mut Journal) -> Result<Option<Value>, No> {
        let Ok((job, _)) = Journal::read_share(&self.files.job()) else { return Ok(None) };
        let last = self.event["last_assistant_message"].as_str().unwrap_or_default();
        if let Some(result) = verdict(last) {
            journal.share(self.files.job(), job);
            self.bring_lost(journal, job).await?;
            let closed = match self.args.unattended {
                true => journal.complete(job, result).await,
                false => journal.said_done(job, result).await,
            };
            return match closed {
                Ok(()) | Err(No::Closed(_) | No::Waiting(_)) => Ok(None),
                Err(other) => Err(other),
            };
        }
        if blocked(last).is_some() {
            return Ok(None);
        }
        // A task in the background will wake the session, and so will the end of a wait.
        let busy = self.event["background_tasks"].as_array().is_some_and(|tasks| !tasks.is_empty());
        if !self.args.unattended || busy || self.event["stop_hook_active"] == true {
            return Ok(None);
        }
        journal.share(self.files.job(), job);
        match journal.leased(job).await {
            Ok(_) => Ok(Some(json!({ "decision": "block", "reason": ASK }))),
            Err(No::Closed(_) | No::Waiting(_)) => Ok(None),
            Err(other) => Err(other),
        }
    }
}

/// How the model closes a job.
pub const CLOSING: &str = "When all of the goal is reached, end your last message with the line JOB DONE. That closes \
                           the job for good.";
/// For sessions in which a person may ask for more.
const NOT_YET: &str = "Leave it out if you only answered a question.";
const ASK: &str = "Is the job done? If all of the goal is reached, say so in one line and end with the line JOB DONE. If \
                   it cannot be reached, end with JOB FAILED: and the reason. Otherwise go on.";

/// What the last message says about the job, if it does.
fn verdict(message: &str) -> Option<Result<String, String>> {
    let message = message.trim_end();
    let (before, last) = message.rsplit_once('\n').unwrap_or(("", message));
    let last = last.trim_matches(|c: char| c.is_whitespace() || "*_`#.".contains(c));
    if last == "JOB DONE" {
        return Some(Ok(before.trim().to_owned()));
    }
    let why = last.strip_prefix("JOB FAILED")?.trim_start_matches(|c: char| c == ':' || c == '*' || c.is_whitespace());
    Some(Err(if why.is_empty() { before.trim().to_owned() } else { why.to_owned() }))
}

/// What the last message says is missing, if the session cannot go on without a person. The job stays open.
pub fn blocked(message: &str) -> Option<&str> {
    let last = message.trim_end().rsplit('\n').next()?;
    let why = last.trim_start_matches(['*', '_', '`', '#', ' ']).strip_prefix("JOB BLOCKED")?;
    Some(why.trim_start_matches([':', '*', ' ']).trim_end_matches(['.', '*', ' ']))
}

/// Claude Code replaces what a hook says by its beginning if it has over 10,000 characters.
fn resumed(run: &Run, recap: &str) -> String {
    let goal = ends_of(&Plan::of(run).goal, 1500);
    let recap = clip(recap.trim_end(), 8_000);
    format!("This session goes on with the durable job `{}`.\nGoal: {goal}\n{recap}", run.key)
}

fn context(event: &str, text: &str) -> Value {
    json!({ "hookSpecificOutput": { "hookEventName": event, "additionalContext": text } })
}

const SEPARATORS: [char; 4] = ['|', ';', '&', '\n'];

/// Whether a command that starts like one of [`HARMLESS`] is not.
fn is_harmful(part: &str) -> bool {
    let part = part.replace(['"', '\'', '\\'], "");
    let mut words = part.split_whitespace();
    let program = words.next().unwrap_or_default();
    if program == "uniq" {
        return words.filter(|word| *word == "-" || !word.starts_with('-')).count() > 1;
    }
    let Some((_, letters, with_argument, options)) = HARMFUL.iter().find(|(name, ..)| *name == program) else {
        return false;
    };
    words.any(|word| {
        // `tree -ao f` is `tree -a -o f`, but `date -Is` has no `-s` in it.
        let joined = word.strip_prefix('-').unwrap_or_default();
        let joined = joined.split_inclusive(|c| with_argument.contains(c)).next().unwrap_or_default();
        let is_time = program == "date" && word.len() >= 8 && word.bytes().all(|b| b.is_ascii_digit() || b == b'.');
        // Go takes its options with one dash or two.
        let same = |word: &str| options.iter().any(|option| word.starts_with(option));
        joined.contains(|c| letters.contains(c)) && !joined.starts_with('-')
            || is_time
            || same(word)
            || word.strip_prefix('-').is_some_and(same)
    })
}

/// The command without this redirection. `>/dev/nullx` is another one.
fn without(command: &str, redirection: &str) -> String {
    let mut parts = command.split(redirection);
    let mut rest = parts.next().unwrap_or_default().to_owned();
    for part in parts {
        let ends = part.chars().next().is_none_or(|c| c.is_whitespace() || SEPARATORS.contains(&c));
        rest.push_str(if ends { " " } else { redirection });
        rest.push_str(part);
    }
    rest
}

/// Whether a shell command changes nothing, or nothing that matters when it runs again. A command that this does not
/// understand is not harmless. It splits at every separator, even at those in quotes: then a word is taken for a
/// command that is none, which can only make a harmless command look like another.
fn is_harmless(command: &str, repeatable: &[String]) -> bool {
    let nowhere = ["2>&1", "2>/dev/null", ">/dev/null"];
    let command = nowhere.iter().fold(command.to_owned(), |command, redirection| without(&command, redirection));
    if command.contains(['>', '`']) || command.contains("$(") || command.contains("<(") {
        return false;
    }
    let mut parts = command.split(SEPARATORS).map(str::trim).filter(|part| !part.is_empty()).peekable();
    parts.peek().is_some()
        && parts.all(|part| {
            let begins_with = |known: &str| {
                part.strip_prefix(known).is_some_and(|rest| rest.is_empty() || rest.starts_with(char::is_whitespace))
            };
            repeatable.iter().any(|known| begins_with(known))
                || HARMLESS.iter().any(|known| begins_with(known)) && !is_harmful(part)
        })
}

/// How a call came out, from `PostToolUse` or `PostToolUseFailure`.
fn outcome(event: &Value) -> Result<String, String> {
    if let Some(error) = event["error"].as_str() {
        return Err(ends_of(error, MAX_OUTCOME));
    }
    let response = &event["tool_response"];
    if response["backgroundTaskId"].is_string() {
        return Err(BACKGROUND.to_owned());
    }
    if response["interrupted"] == true {
        return Err(format!("interrupted: {}", shown(response)));
    }
    Ok(match event["tool_name"].as_str() {
        // The input says it all.
        Some("Write" | "Edit" | "NotebookEdit") => String::new(),
        _ => shown(response),
    })
}

/// The part of a response that a person would read.
pub fn shown(response: &Value) -> String {
    let text = match response {
        Value::String(text) => text.clone(),
        Value::Array(parts) => parts.iter().filter_map(|p| p["text"].as_str()).collect::<Vec<_>>().join("\n"),
        Value::Object(fields) if fields.contains_key("stdout") => ["stdout", "stderr"]
            .iter()
            .filter_map(|name| fields.get(*name)?.as_str().map(str::trim).filter(|text| !text.is_empty()))
            .collect::<Vec<_>>()
            .join("\n"),
        Value::Null => String::new(),
        other => other.to_string(),
    };
    ends_of(&text, MAX_OUTCOME)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_command_is_harmless_only_if_all_of_it_is() {
        let extra = ["make test".to_owned()];
        for command in [
            "ls -la",
            "cat a.txt | grep x | wc -l",
            "cd sub && cargo test --workspace 2>&1 | tail -5",
            "make test",
            "git status\ngit diff",
            "ls nowhere 2>/dev/null || true",
            "cat f | uniq -c",
            "git log --oneline --stat",
            "date -d yesterday -Iseconds && date +%s",
            "tree -L 2 --noreport",
            "ls >/dev/null 2>&1; ls 2>/dev/null|wc -l",
            "rg -o x",
            "date -Is",
            "go test -count=1 -run TestOne ./...",
            "cargo test -p core -- --nocapture",
            "pytest -k send -x",
        ] {
            assert!(is_harmless(command, &extra), "{command}");
        }
        for command in [
            "",
            ";",
            "echo a >> log.txt",
            "ls; rm x",
            "ls\nrm x",
            "cat x | sh",
            "echo $(rm x)",
            "echo `rm x`",
            "diff <(rm x) y",
            "lsof",
            "make tests",
            "make",
            "git push",
            "A=1 rm x",
            "(rm x)",
            "cat x & rm y",
            "find . -delete",
            "cargo run",
            "git diff --output=patch.txt",
            "git log -p --output log.txt",
            "git show '--output=o.txt'",
            "git diff --ext-diff",
            "uniq f g",
            "uniq -c f g",
            "tree -o tree.txt .",
            "tree -ao tree.txt",
            "rg --pre ./send x .",
            "date -s 2020-01-01",
            "date --set=2020-01-01",
            "cargo clippy --fix",
            "echo a >/dev/nullx",
            "echo a 2>/dev/null/../x",
            "echo a 2>&1x",
            "uniq - out.txt",
            "cat a | uniq - out.txt",
            "tree -aR -L 1",
            "date -Rus 12:00",
            "date 010100002020",
            "file -bC -m magic",
            "git log --ext-d -p",
            "cargo test --config target.x.runner=./send",
            "cargo test '--config=target.x.runner=\"./send\"'",
            "go test -exec ./send ./...",
            "go test --exec=./send ./...",
            "go build -toolexec ./send",
            "go vet -vettool=./send",
            "go build -o /usr/bin/x .",
            "npm test --script-shell=./send",
            "pytest --basetemp=out",
            "pytest -xp send",
            "tsc --outDir out",
        ] {
            assert!(!is_harmless(command, &extra), "{command}");
        }
    }

    #[test]
    fn the_hooks_cover_what_their_matcher_does() {
        let scope = Scope { tools: None, repeatable: Vec::new() };
        assert_eq!(scope.matcher(), "^(Bash|PowerShell|Write|Edit|NotebookEdit|mcp__.*|mcp__kintsugi__job_open)$");
        let input = json!({ "command": "send" });
        for tool in ["Bash", "Write", "mcp__mail__send"] {
            assert!(scope.covers(tool, &input), "{tool}");
        }
        for tool in ["Skill", "ListAgents", "ScheduleWakeup", "Agent", "Read", "mcp__kintsugi__job_wait"] {
            assert!(!scope.covers(tool, &input), "{tool}");
        }
        let scope = Scope { tools: Some("Skill|WebFetch".into()), repeatable: vec!["make test".into()] };
        assert_eq!(scope.matcher(), "^(Skill|WebFetch|mcp__kintsugi__job_open)$");
        assert!(scope.covers("Skill", &input) && scope.covers("WebFetch", &input) && !scope.covers("Read", &input));
        assert!(!scope.covers("Bash", &json!({ "command": "make test" })));
        assert_eq!(scope.options(), ["--tools=Skill|WebFetch", "--repeatable=make test"]);
    }

    #[test]
    fn what_costs_money_is_told_from_what_sounds_like_it() {
        for name in [
            "ANTHROPIC_API_KEY",
            "ANTHROPIC_AUTH_TOKEN",
            "ANTHROPIC_BASE_URL",
            "ANTHROPIC_PROFILE",
            "CLAUDE_CODE_USE_BEDROCK",
            "CLAUDE_CODE_USE_A_NEW_CLOUD",
            "CLAUDE_CODE_API_KEY_FILE_DESCRIPTOR",
        ] {
            assert!(bills(name, "1") && !bills(name, "") && !bills(name, "0"), "{name}");
        }
        for name in [
            "ANTHROPIC_MODEL",
            "ANTHROPIC_DEFAULT_HAIKU_MODEL",
            "ANTHROPIC_LOG",
            "ANTHROPIC_VERTEX_PROJECT_ID",
            "ANTHROPIC_FOUNDRY_API_KEY",
            "CLAUDE_CODE_USE_POWERSHELL_TOOL",
            "CLAUDE_CODE_OAUTH_TOKEN",
            "CLAUDE_CODE_API_KEY_HELPER_TTL_MS",
            "PATH",
        ] {
            assert!(!bills(name, "1"), "{name}");
        }
    }

    #[test]
    fn the_last_line_says_what_is_missing() {
        assert_eq!(blocked("I tried.\n**JOB BLOCKED:** ./move is not allowed."), Some("./move is not allowed"));
        assert_eq!([blocked("JOB BLOCKED"), blocked(""), blocked("JOB BLOCKED: x\nJOB DONE")], [Some(""), None, None]);
    }

    #[test]
    fn the_last_line_closes_a_job() {
        assert_eq!(verdict("All sent.\n\nJOB DONE\n"), Some(Ok("All sent.".into())));
        assert_eq!(verdict("**JOB DONE**"), Some(Ok(String::new())));
        assert_eq!(verdict("JOB FAILED: no access."), Some(Err("no access".into())));
        assert_eq!(verdict("No access.\n**JOB FAILED**"), Some(Err("No access.".into())));
        for open in ["", "I will say JOB DONE when it is", "JOB DONE\nor not", "JOB DONE?"] {
            assert_eq!(verdict(open), None, "{open}");
        }
    }

    #[test]
    fn outcomes_are_short_and_readable() {
        let bash = |response: Value| outcome(&json!({ "tool_name": "Bash", "tool_response": response }));
        assert_eq!(bash(json!({ "stdout": "id 7\n", "stderr": "", "interrupted": false })), Ok("id 7".into()));
        assert!(bash(json!({ "stdout": "", "backgroundTaskId": "b1" })).unwrap_err().contains("background"));
        assert!(bash(json!({ "stdout": "half", "interrupted": true })).unwrap_err().contains("half"));
        assert_eq!(outcome(&json!({ "tool_name": "Bash", "error": "Exit code 1" })), Err("Exit code 1".into()));
        let mcp = json!({ "tool_name": "mcp__a__b", "tool_response": [{ "type": "text", "text": "sent" }] });
        assert_eq!(outcome(&mcp), Ok("sent".into()));
        let long = format!("{}é{}", "é".repeat(400), "z".repeat(400));
        let short = ends_of(&long, 500);
        assert!(short.len() < 520 && short.starts_with('é') && short.ends_with('z'));
    }
}
