//! `kin mcp`: the journal as tools for Claude Code, over the Model Context Protocol on stdin and stdout.
//!
//! One JSON-RPC message per line. Two generations of the protocol are spoken: since 2026-07-28 every request
//! carries its version in `_meta`, before that a session began with `initialize`. The tools themselves keep no
//! session: a job is named by the handle that `job_open` gave out, see [`journal`].
//!
//! Requests are answered in the order they come, because a model may send several together. Only `job_wait` lets
//! others pass.
pub mod effects;
pub mod journal;
pub mod store;

use crate::cluster::Home;
use crate::hook::SessionFiles;
use crate::{local, Result};
use journal::{Handle, Journal, No, Said};
use serde::de::DeserializeOwned;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io;
use std::ops::ControlFlow;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use store::{quoted, Place, Store};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, Mutex};
use tokio::task::{AbortHandle, JoinSet};
use tokio::time::{interval, sleep, Instant};

/// Speaks per request, without a handshake.
const MODERN: &str = "2026-07-28";
/// Begin with `initialize`. 2025-03-26 is left out because it demands batches, which came and went with it.
const LEGACY: [&str; 3] = ["2025-11-25", "2025-06-18", "2024-11-05"];
/// Longer lines are refused without being kept.
const MAX_LINE: usize = 4 << 20;
/// The definitions only change with the binary.
const TTL_MS: u64 = 3_600_000;

const INSTRUCTIONS: &str = "\
A journal on disk for jobs that must survive a crash, a usage limit or a lost session without repeating what is done. \
Use it for work of several steps with effects that must not happen twice or be lost (migrations, releases, bulk changes, \
sending, paying), for long work, and when asked to resume or continue a job. Not for quick tasks or for reading.\n\
job_open first, with a key that a later session would choose too. Then step_begin, act, step_end with `next`, act, \
step_end with `next`, and so on; the last step_end has no `next`. Act only on \"Go\", so never send a step and its action \
in one message. \"Already done\": skip it, use the result. \"IN DOUBT\": look at the real world, then step_resolve. \
Finish with job_close.\n\
If you lost track of a job, call `jobs`, then job_open.\n\
If the user wants a job to go on alone, without this chat and through usage limits, do not work on it here, however short it \
is. Run `KIN run STORE --background --key KEY -- \"GOAL\" --permission-mode acceptEdits --allowedTools 'Bash(PROGRAM *)'`, \
with a rule for every program that it needs and the model of this session. If this session has the job open, give its \
goal word for word, add --take before the --, and leave the job alone from then on.";

#[derive(clap::Args, Debug)]
pub struct Args {
    /// Folder of the local store [default: ~/.local/share/kintsugi]
    #[arg(long)]
    pub data: Option<PathBuf>,
    /// Set by `kin run`: keep the lease on the job of this session, whose journal the hooks write
    #[arg(long, hide = true)]
    pub session: Option<String>,
}

/// Serves until the client hangs up.
pub async fn run(args: Args, home: Option<&Home>) -> Result<()> {
    // Ctrl-Z in Claude Code stops its whole process group. If this process has the store open, that would lock
    // out every other session, so it does not take part.
    let _caught = local::ctrl_z()?;
    let place = Place::new(args.data, home)?;
    let mut journal = Journal::new(Store::open(place.clone())?);
    let mut job = None;
    if let Some(id) = args.session {
        let files = SessionFiles::new(&place.files(), &id).ok_or("not the id of a session")?;
        let (handle, _) = Journal::read_share(&files.job())?;
        journal.share(files.job(), handle);
        journal.unattended = true;
        job = Some(handle);
    }
    serve(BufReader::new(tokio::io::stdin()), tokio::io::stdout(), journal, job).await?;
    Ok(())
}

/// With a `job` this is the companion of a session whose journal the hooks write: it holds the lease and can wait,
/// and that is all it offers.
async fn serve<R, W>(mut input: R, mut output: W, journal: Journal, job: Option<Handle>) -> io::Result<()>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let (out, mut lines) = mpsc::unbounded_channel::<Value>();
    let writer = tokio::spawn(async move {
        while let Some(message) = lines.recv().await {
            output.write_all(format!("{message}\n").as_bytes()).await?;
            output.flush().await?;
        }
        io::Result::Ok(())
    });
    // `kin` need not be on the PATH.
    let kin = std::env::current_exe().map_or("kin".to_owned(), |path| quoted(&path));
    let instructions = INSTRUCTIONS.replace("KIN", &kin).replace("STORE", &journal.store.place.in_a_shell());
    let journal = Arc::new(Mutex::new(journal));
    // Dropped, and thereby stopped, with this future.
    let mut background = JoinSet::new();
    background.spawn(renew(journal.clone()));
    let mut server = Server { journal, instructions, job, out, background, waits: HashMap::new() };

    let mut line = Vec::new();
    while !writer.is_finished() {
        match read_line(&mut input, &mut line).await? {
            Line::End => break,
            Line::TooLong => server.send(Err((-32600, "message too long".into(), Value::Null)), Value::Null),
            Line::Whole => match serde_json::from_slice(&line) {
                Ok(message) => server.receive(message).await,
                Err(e) => server.send(Err((-32700, format!("not JSON: {e}"), Value::Null)), Value::Null),
            },
        }
    }
    drop(server);
    writer.await?
}

async fn renew(journal: Arc<Mutex<Journal>>) {
    let mut due = interval(journal::LOOK_EVERY);
    let all = journal::RENEW_EVERY.as_secs() / journal::LOOK_EVERY.as_secs();
    let mut looks = 0;
    loop {
        due.tick().await;
        journal.lock().await.renew(looks % all != 0).await;
        looks += 1;
    }
}

/// A result, or an error as code, message and data.
type Outcome = Result<Value, (i32, String, Value)>;

struct Server {
    journal: Arc<Mutex<Journal>>,
    instructions: String,
    job: Option<Handle>,
    out: mpsc::UnboundedSender<Value>,
    background: JoinSet<()>,
    /// `job_wait` calls under way, by request id.
    waits: HashMap<String, AbortHandle>,
}

impl Server {
    fn send(&self, outcome: Outcome, id: Value) {
        let _ = self.out.send(response(outcome, id));
    }

    async fn receive(&mut self, message: Value) {
        let Some(method) = message["method"].as_str() else {
            // An answer to a question we never ask, or nonsense.
            if message.get("result").or(message.get("error")).is_none() {
                self.send(Err((-32600, "not a request".into(), Value::Null)), Value::Null);
            }
            return;
        };
        let params = &message["params"];
        let id = match message.get("id") {
            None => return self.notified(method, params),
            Some(id) if id.is_string() || id.is_number() => id.clone(),
            Some(_) => {
                return self.send(Err((-32600, "`id` must be a string or a number".into(), Value::Null)), Value::Null)
            }
        };
        let version = &params["_meta"]["io.modelcontextprotocol/protocolVersion"];
        let modern = !version.is_null();
        if modern && version != MODERN {
            let data = json!({ "supported": supported(), "requested": version });
            return self.send(Err((-32022, "Unsupported protocol version".into(), data)), id);
        }
        let outcome = match method {
            "server/discover" => Ok(json!({
                "supportedVersions": supported(),
                "capabilities": { "tools": {} },
                "_meta": { "io.modelcontextprotocol/serverInfo": server_info() },
                "instructions": self.instructions(),
                "ttlMs": TTL_MS,
                "cacheScope": "public",
            })),
            "initialize" => {
                let wanted = params["protocolVersion"].as_str().unwrap_or_default();
                Ok(json!({
                    "protocolVersion": LEGACY.iter().find(|v| **v == wanted).unwrap_or(&LEGACY[0]),
                    "capabilities": { "tools": {} },
                    "serverInfo": server_info(),
                    "instructions": self.instructions(),
                }))
            }
            "ping" => Ok(json!({})),
            "tools/list" => Ok(json!({ "tools": self.tools(), "ttlMs": TTL_MS, "cacheScope": "public" })),
            "tools/call" if params["name"] == "job_wait" => return self.wait(id, params["arguments"].clone(), modern),
            "tools/call" => self.call(&params["name"], params["arguments"].clone()).await,
            _ => Err((-32601, format!("unknown method {method}"), Value::Null)),
        };
        self.send(outcome.map(|r| complete(r, modern)), id);
    }

    fn instructions(&self) -> &str {
        // The prompt of `kin run` says what little there is to say.
        self.job.map_or(&self.instructions, |_| "")
    }

    fn tools(&self) -> Value {
        match self.job {
            Some(_) => json!([wait_tool()]),
            None => tools(),
        }
    }

    fn notified(&mut self, method: &str, params: &Value) {
        if method == "notifications/cancelled" {
            if let Some(wait) = self.waits.remove(&params["requestId"].to_string()) {
                wait.abort();
            }
        }
    }

    async fn call(&self, tool: &Value, arguments: Value) -> Outcome {
        if self.job.is_some() {
            return Err((-32602, format!("unknown tool {tool}"), Value::Null));
        }
        let mut journal = self.journal.lock().await;
        let said = async {
            let text = match tool.as_str().unwrap_or_default() {
                "job_open" => journal.open(parse(arguments)?).await?,
                "step_begin" => journal.begin(parse(arguments)?).await?,
                "step_end" => journal.end(parse(arguments)?).await?,
                "step_resolve" => journal.resolve(parse(arguments)?).await?,
                "job_close" => journal.close(parse(arguments)?).await?,
                "jobs" => journal.jobs().await?,
                _ => return Ok(None),
            };
            Ok(Some(text))
        };
        match said.await.transpose() {
            Some(said) => Ok(content(said)),
            None => Err((-32602, format!("unknown tool {tool}"), Value::Null)),
        }
    }

    fn wait(&mut self, id: Value, mut arguments: Value, modern: bool) {
        self.waits.retain(|_, wait| !wait.is_finished());
        while self.background.try_join_next().is_some() {}
        let (journal, out, key) = (self.journal.clone(), self.out.clone(), id.to_string());
        if let (Some(job), Some(fields)) = (self.job, arguments.as_object_mut()) {
            fields.insert("job".to_owned(), job.to_string().into());
        }
        let wait = self.background.spawn(async move {
            let said = match parse(arguments) {
                Ok(a) => wait(&journal, a).await,
                Err(e) => Err(e),
            };
            let _ = out.send(response(Ok(complete(content(said), modern)), id));
        });
        self.waits.insert(key, wait);
    }
}

async fn wait(journal: &Mutex<Journal>, a: journal::Wait) -> Said {
    let until = Instant::now() + journal::WAIT;
    let seq = match journal.lock().await.wait(&a).await? {
        ControlFlow::Break(text) => return Ok(text),
        ControlFlow::Continue(seq) => seq,
    };
    loop {
        if let Some(text) = journal.lock().await.waited(a.job, seq).await? {
            return Ok(text);
        }
        if Instant::now() >= until {
            return journal.lock().await.still_waiting(a.job).await;
        }
        sleep(Duration::from_millis(500)).await;
    }
}

fn parse<T: DeserializeOwned>(arguments: Value) -> Result<T, No> {
    let arguments = if arguments.is_null() { json!({}) } else { arguments };
    serde_json::from_value(arguments).map_err(|e| No::Refused(format!("Wrong arguments: {e}")))
}

fn content(said: Said) -> Value {
    let is_error = said.is_err();
    let text = said.unwrap_or_else(|e| e.to_string());
    json!({ "content": [{ "type": "text", "text": text }], "isError": is_error })
}

fn complete(mut result: Value, modern: bool) -> Value {
    if modern {
        result["resultType"] = "complete".into();
    }
    result
}

fn response(outcome: Outcome, id: Value) -> Value {
    match outcome {
        Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
        Err((code, message, Value::Null)) => {
            json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
        }
        Err((code, message, data)) => {
            json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message, "data": data } })
        }
    }
}

fn supported() -> Vec<&'static str> {
    [MODERN].into_iter().chain(LEGACY).collect()
}

fn server_info() -> Value {
    json!({ "name": "kintsugi", "version": env!("CARGO_PKG_VERSION") })
}

fn tool(name: &str, about: &str, properties: Value, required: &[&str]) -> Value {
    json!({
        "name": name,
        "description": about,
        "inputSchema": { "type": "object", "properties": properties, "required": required },
        "annotations": { "readOnlyHint": name == "jobs", "destructiveHint": false, "openWorldHint": false },
    })
}

/// The only tool of a session whose journal the hooks write.
fn wait_tool() -> Value {
    tool(
        "job_wait",
        "Wait for a person's approval, or for a time, even across restarts. Call it again while the wait goes on. Once \
         it has given the answer, or said that the time is over, the next call begins a new wait. It cannot give a \
         permission that Claude Code refused: for that, end with JOB BLOCKED: and the call.",
        json!({ "for": { "type": "string", "description": "approval, or a time such as 90s, 30m, 2h, 1d" } }),
        &["for"],
    )
}

/// What the model reads. Every word costs context in every session that loads it, so there are few.
fn tools() -> Value {
    let job = json!({ "type": "string", "description": "Handle from job_open" });
    let step = json!({ "type": "integer", "description": "Number from step_begin" });
    let name = json!({ "type": "string", "description": "Unique in the job: the same name is the same step" });
    let kind = json!({
        "type": "string",
        "enum": ["repeatable", "keyed", "once"],
        "description": "repeatable: harmless if run twice (build, test, write a whole file). keyed: the service takes an \
                        idempotency key, and you get one. once (default): all else, such as append, send, push, pay",
    });
    let input = json!({
        "type": "string",
        "description": "What it will do to what, so that a later session can check if it happened",
    });
    json!([
        tool(
            "job_open",
            "Start a durable job, or resume it: same key, same job. Returns its handle and, when resuming, what is \
             finished, in doubt and left. Call it again whenever you lost track. Takes the job from any other session.",
            json!({
                "key": { "type": "string", "description": "The key the person gave. Else a name a later session would choose too, e.g. release-2.4" },
                "goal": { "type": "string", "description": "For a new job: the whole task, for a session that knows nothing else" },
                "steps": { "type": "array", "items": { "type": "string" }, "description": "For a new job: planned step names in order, without the waits" },
            }),
            &["key"],
        ),
        tool(
            "step_begin",
            "Call before every action with an effect, and act only when it says Go. Otherwise: Already done (skip it, use \
             the result) or IN DOUBT (check first). One step at a time, one effect per step.",
            json!({
                "job": job,
                "name": name,
                "kind": kind,
                "input": input,
            }),
            &["job", "name", "input"],
        ),
        tool(
            "step_end",
            "Call right after the action. If another step follows, begin it here with `next`, which saves a call: the \
             answer covers both.",
            json!({
                "job": job,
                "step": step,
                "ok": { "type": "boolean", "description": "false only if it surely had no effect. If you cannot tell, call step_begin again" },
                "result": { "type": "string", "description": "Short: what later steps or sessions need, such as ids" },
                "next": {
                    "type": "object",
                    "description": "The next step, as for step_begin. Act on it only if the answer says Go",
                    "properties": { "name": { "type": "string" }, "kind": { "enum": ["repeatable", "keyed", "once"] }, "input": { "type": "string" } },
                    "required": ["name", "input"],
                },
            }),
            &["job", "step", "ok"],
        ),
        tool(
            "step_resolve",
            "Settle a step that is IN DOUBT, after looking at the real world.",
            json!({
                "job": job,
                "step": step,
                "happened": { "type": "boolean" },
                "result": { "type": "string", "description": "If it happened: its result" },
            }),
            &["job", "step", "happened"],
        ),
        tool(
            "job_wait",
            "Wait for a person's approval, or for a time, even across restarts. Call it again while the wait goes on. \
             Once it has given the answer, or said that the time is over, the next call begins a new wait. A wait is \
             no step: call this between steps, without step_begin.",
            json!({
                "job": job,
                "for": { "type": "string", "description": "approval, or a time such as 90s, 30m, 2h, 1d" },
            }),
            &["job", "for"],
        ),
        tool(
            "job_close",
            "End the job for good, once all of it is done or it has failed.",
            json!({
                "job": job,
                "result": { "type": "string" },
                "ok": { "type": "boolean", "description": "false if the job failed. Default true" },
                "skip": { "type": "boolean", "description": "true to close although planned steps are not done" },
            }),
            &["job", "result"],
        ),
        tool("jobs", "List open jobs, for a session that does not know the key.", json!({}), &[]),
    ])
}

#[derive(Debug, PartialEq)]
enum Line {
    Whole,
    TooLong,
    End,
}

/// Reads the next line that is not blank into `line`, and never more than [`MAX_LINE`] of it into memory.
async fn read_line(input: &mut (impl AsyncBufRead + Unpin), line: &mut Vec<u8>) -> io::Result<Line> {
    line.clear();
    let mut too_long = false;
    loop {
        let chunk = input.fill_buf().await?;
        let end = chunk.iter().position(|b| *b == b'\n');
        let taken = end.unwrap_or(chunk.len());
        too_long |= line.len() + taken > MAX_LINE;
        if !too_long {
            line.extend_from_slice(&chunk[..taken]);
        }
        let over = chunk.is_empty() || end.is_some();
        let at_end = chunk.is_empty();
        input.consume(taken + usize::from(end.is_some()));
        if !over {
            continue;
        }
        if too_long {
            return Ok(Line::TooLong);
        }
        if !line.trim_ascii().is_empty() {
            return Ok(Line::Whole);
        }
        if at_end {
            return Ok(Line::End);
        }
        line.clear();
    }
}
