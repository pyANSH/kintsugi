//! The way to talk to a cluster from Rust.
//!
//! A request that got no answer is repeated, at whichever node leads by then, with the same `client` and `seq`,
//! so it takes effect once however often it is sent. That needs one request at a time per client, which is why
//! every call takes `&mut self`. Whoever wants two at once makes two clients.
//!
//! Which node leads is asked of all nodes at once. So a new client does not lose its patience on nodes that are
//! frozen, however many there are, as long as a majority is not.
use crate::cluster::Cluster;
use crate::http::MAX_BODY;
use crate::local::random;
use crate::proof::{self, Caller, Said, Silence};
use crate::server::{Call, Status};
use futures_util::stream::{FuturesUnordered, StreamExt};
use kintsugi_core::engine::{ClientId, Command, Millis, Query, QueryReply, Reply, Run, RunId, Stats};
use kintsugi_core::raft::NodeId;
use reqwest::{redirect::Policy, Method, StatusCode};
use serde::{de::DeserializeOwned, Serialize};
use std::fmt;
use std::time::{Duration, Instant};
use tokio::time::sleep;

/// A node that is up answers well within this, on top of the time the caller asked it to wait.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(3);
/// The same without anything to decide.
const STATUS_TIMEOUT: Duration = Duration::from_secs(1);
const CONNECT_TIMEOUT: Duration = Duration::from_millis(500);
const RETRY: (Duration, Duration) = (Duration::from_millis(20), Duration::from_millis(400));

#[derive(Clone, Debug)]
pub enum Error {
    /// No node gave an answer in time. A command may or may not take effect.
    Unavailable(String),
    /// Repeating will not help: wrong token, malformed or too large.
    Refused(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Error::Unavailable(why) => write!(f, "the cluster does not answer: {why}"),
            Error::Refused(why) => write!(f, "the cluster refuses the request: {why}"),
        }
    }
}

impl std::error::Error for Error {}

type Result<T> = std::result::Result<T, Error>;

pub struct Client {
    caller: Caller,
    /// `host:port` of every node.
    nodes: Vec<(NodeId, String)>,
    id: ClientId,
    seq: u64,
    /// The node that led when we last heard, by position.
    leader: Option<usize>,
    patience: Duration,
}

/// What one attempt came to.
enum Attempt<T> {
    Answer(T),
    /// This node, by position, should know.
    Ask(usize),
    Failed(String),
}

impl Client {
    pub fn new(cluster: &Cluster, token: &str) -> Client {
        let http = reqwest::Client::builder()
            .redirect(Policy::none()) // a request is made for one node
            .no_proxy()
            .connect_timeout(CONNECT_TIMEOUT)
            .build()
            .expect("no TLS and no files involved");
        Client {
            caller: Caller::new(http, token),
            nodes: cluster.nodes.iter().map(|m| (m.id, m.http.clone())).collect(),
            // Never 0, that is the leader itself.
            id: random().expect("the system has randomness") | 1,
            seq: 0,
            leader: None,
            patience: Duration::from_secs(30),
        }
    }

    /// How long a request is repeated before it fails as `Unavailable`. Keep it well below
    /// [`SESSION_IDLE_MS`](kintsugi_core::engine::SESSION_IDLE_MS), after which the cluster forgets this client.
    pub fn patience(mut self, patience: Duration) -> Client {
        self.patience = patience;
        self
    }

    pub async fn call(&mut self, cmd: Command) -> Result<Reply> {
        self.call_and_wait(cmd, Duration::ZERO).await
    }

    pub async fn query(&mut self, query: &Query) -> Result<QueryReply> {
        self.ask("/v1/query", query, Duration::ZERO).await
    }

    /// The run, and whether it was there before. Then it is the job that was submitted first under this key, which
    /// may be another one.
    pub async fn submit(&mut self, key: &str, agent: &str, input: &str, token_budget: u64) -> Result<(RunId, bool)> {
        let (key, agent, input) = (key.to_owned(), agent.to_owned(), input.to_owned());
        match self.call(Command::Submit { key, agent, input, token_budget }).await? {
            Reply::Submitted { run, existing } => Ok((run, existing)),
            other => Err(unexpected(other)),
        }
    }

    /// For workers: asks for a run of one of these agents, or of any if there is no name in the list, and waits up
    /// to `wait` for one to become ready.
    pub async fn poll(&mut self, worker: u64, agents: &[String], lease_ms: Millis, wait: Duration) -> Result<Reply> {
        self.call_and_wait(Command::Poll { worker, agents: agents.to_vec(), lease_ms }, wait).await
    }

    /// `NotFound` and `Fenced`: there is no such run, or it is over.
    pub async fn signal(&mut self, run: RunId, name: &str, payload: &str) -> Result<Reply> {
        self.call(Command::Signal { run, name: name.to_owned(), payload: payload.to_owned() }).await
    }

    pub async fn run(&mut self, id: RunId) -> Result<Option<Run>> {
        self.one_run(&Query::Run(id)).await
    }

    pub async fn run_by_key(&mut self, key: &str) -> Result<Option<Run>> {
        self.one_run(&Query::RunByKey(key.to_owned())).await
    }

    /// Newest first. A node sends a long list in parts. Then the later runs in it are as they were a moment after the
    /// first ones.
    pub async fn runs(&mut self, limit: u32) -> Result<Vec<Run>> {
        let mut runs: Vec<Run> = Vec::new();
        loop {
            let left = limit.saturating_sub(runs.len() as u32);
            let before = runs.last().map(|run| run.id);
            if left == 0 || before == Some(1) {
                return Ok(runs);
            }
            let QueryReply::Runs(mut part) = self.query(&Query::Runs { limit: left, before }).await? else {
                return Err(Error::Refused("it did not answer with a list of runs".into()));
            };
            // A node of an earlier version does not know `before`, and has sent all there is the first time.
            part.retain(|run| before.is_none_or(|before| run.id < before));
            if part.is_empty() {
                return Ok(runs);
            }
            runs.extend(part);
        }
    }

    pub async fn stats(&mut self) -> Result<Stats> {
        match self.query(&Query::Stats).await? {
            QueryReply::Stats(stats) => Ok(stats),
            other => Err(unexpected(other)),
        }
    }

    /// What this one node says about itself. Asked once.
    pub async fn status(&self, node: NodeId, timeout: Duration) -> Result<Status> {
        self.about(node, "/v1/status", timeout).await
    }

    /// The same with the digest of the node's state, which takes it a while if there is much of that.
    pub async fn fingerprint(&self, node: NodeId, timeout: Duration) -> Result<Status> {
        self.about(node, "/v1/status?digest=true", timeout).await
    }

    async fn about(&self, node: NodeId, path: &str, timeout: Duration) -> Result<Status> {
        let said = self.one(node, (Method::GET, path), Vec::new(), timeout).await?;
        serde_json::from_slice(&said.body).map_err(|e| Error::Unavailable(e.to_string()))
    }

    /// Tells this one node whose frames to throw away from now on, instead of those it was told before.
    pub async fn refuse(&self, node: NodeId, others: &[NodeId], timeout: Duration) -> Result<()> {
        let others = serde_json::to_vec(others).map_err(|e| Error::Refused(e.to_string()))?;
        self.one(node, (Method::POST, "/v1/refuse"), others, timeout).await.map(drop)
    }

    async fn one(&self, node: NodeId, what: (Method, &str), body: Vec<u8>, timeout: Duration) -> Result<Said> {
        let Some((_, address)) = self.nodes.iter().find(|(id, _)| *id == node) else {
            return Err(Error::Refused(format!("node {node} is not in the cluster")));
        };
        match self.caller.ask(&proof::node(node), address, what, body, timeout).await {
            Ok(said) if said.status.is_success() => Ok(said),
            Ok(said) => Err(Error::Unavailable(said.error())),
            Err(Silence::Turned(why)) => Err(Error::Refused(why)),
            Err(silence) => Err(Error::Unavailable(silence.why())),
        }
    }

    async fn one_run(&mut self, query: &Query) -> Result<Option<Run>> {
        match self.query(query).await? {
            QueryReply::Run(run) => Ok(run.map(|r| *r)),
            other => Err(unexpected(other)),
        }
    }

    async fn call_and_wait(&mut self, cmd: Command, wait: Duration) -> Result<Reply> {
        self.seq += 1;
        let call = Call { client: self.id, seq: self.seq, cmd, wait_ms: wait.as_millis() as u64 };
        self.ask("/v1/call", &call, wait).await
    }

    async fn ask<T: DeserializeOwned>(&mut self, path: &str, body: &impl Serialize, wait: Duration) -> Result<T> {
        let body = serde_json::to_vec(body).map_err(|e| Error::Refused(e.to_string()))?;
        // The node would say so too, but it hangs up in the middle of the request, and that answer can get lost.
        if body.len() > MAX_BODY {
            let why = format!("the request has {} bytes, and {MAX_BODY} are allowed", body.len());
            return Err(Error::Refused(why));
        }
        let deadline = Instant::now() + self.patience + wait;
        let mut pause = RETRY.0;
        let mut redirected = false;
        loop {
            let attempt = match self.leader {
                Some(at) => self.attempt(at, path, &body, wait).await?,
                None => self.find_leader().await?,
            };
            let why = match attempt {
                Attempt::Answer(answer) => return Ok(answer),
                Attempt::Ask(leader) => {
                    // Follow at once, but two nodes that point at each other are having an election.
                    if self.leader.replace(leader).is_none() || !std::mem::replace(&mut redirected, true) {
                        continue;
                    }
                    "the nodes do not agree on a leader".to_owned()
                }
                Attempt::Failed(why) => {
                    self.leader = None;
                    why
                }
            };
            redirected = false;
            if Instant::now() + pause > deadline {
                return Err(Error::Unavailable(why));
            }
            sleep(pause).await;
            pause = (pause * 2).min(RETRY.1);
        }
    }

    /// The first node that says that it leads. Waits for the slow ones only if none does.
    async fn find_leader<T>(&self) -> Result<Attempt<T>> {
        let ask = |(at, (id, _)): (usize, &(NodeId, String))| {
            let id = *id;
            async move { (at, self.status(id, STATUS_TIMEOUT).await) }
        };
        let mut asked: FuturesUnordered<_> = self.nodes.iter().enumerate().map(ask).collect();
        let (mut answers, mut refusals, mut trouble) = (0, 0, None);
        while let Some((at, status)) = asked.next().await {
            match status {
                Ok(status) if status.node.role == "leader" => return Ok(Attempt::Ask(at)),
                Ok(_) => answers += 1,
                Err(e) => {
                    refusals += usize::from(matches!(e, Error::Refused(_)));
                    trouble = Some((at, e));
                }
            }
        }
        match trouble {
            // Not if only some say so: a stranger on the port of a dead node can, while the others start.
            Some((_, Error::Refused(why))) if refusals == self.nodes.len() => Err(Error::Refused(why)),
            Some((at, Error::Unavailable(why) | Error::Refused(why))) => {
                let (all, address) = (self.nodes.len(), &self.nodes[at].1);
                Ok(Attempt::Failed(format!("{answers} of {all} nodes do, and none of them leads. {address}: {why}")))
            }
            None => Ok(Attempt::Failed("no node leads".into())),
        }
    }

    async fn attempt<T: DeserializeOwned>(
        &self,
        at: usize,
        path: &str,
        body: &[u8],
        wait: Duration,
    ) -> Result<Attempt<T>> {
        let (id, address) = &self.nodes[at];
        let (to, what) = (proof::node(*id), (Method::POST, path));
        let said = match self.caller.ask(&to, address, what, body.to_vec(), wait + ANSWER_TIMEOUT).await {
            Ok(said) => said,
            Err(silence) => return Ok(Attempt::Failed(format!("{address}: {}", silence.why()))),
        };
        if said.status == StatusCode::TEMPORARY_REDIRECT {
            let to = said.location;
            // Only to nodes we know: a request is made for one of them.
            let known = self.nodes.iter().position(|(_, a)| to == format!("http://{a}{path}"));
            return Ok(known.map_or(Attempt::Failed(format!("{address} sent us to {to:?}")), Attempt::Ask));
        }
        // These two come with our token when this process, or the node, slept in the middle.
        let slept = [StatusCode::REQUEST_TIMEOUT, StatusCode::UNAUTHORIZED].contains(&said.status);
        if said.status.is_client_error() && !slept {
            return Err(Error::Refused(format!("{}, {}", said.status, said.error())));
        }
        if !said.status.is_success() {
            return Ok(Attempt::Failed(format!("{address}: {}", said.error())));
        }
        let answer = serde_json::from_slice(&said.body);
        Ok(answer.map_or_else(|e| Attempt::Failed(format!("{address}: {e}")), Attempt::Answer))
    }
}

/// The innermost cause; the outer ones only repeat the address.
pub(crate) fn reason(e: &reqwest::Error) -> String {
    let mut cause: &dyn std::error::Error = e;
    while let Some(inner) = cause.source() {
        cause = inner;
    }
    cause.to_string()
}

fn unexpected(reply: impl fmt::Debug) -> Error {
    Error::Refused(format!("unexpected reply {reply:?}"))
}
