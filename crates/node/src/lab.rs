//! `kin lab`: the lab page, and next to a running cluster the way to watch it and to break it.
//!
//! | route | does |
//! |---|---|
//! | `GET /` | the page |
//! | `GET /v1/live` | the cluster as a stream of `View`s |
//! | `POST /v1/act` | an [`Op`], as the simulator takes them, done to the real cluster. 409: it was not done. 504: nobody knows, and it may still take effect |
//!
//! It only listens on this machine and only answers to its own name, so that no page of somebody else can read along,
//! and no other page may put this one into a frame.
//!
//! Every user of the machine can reach the port. So next to a cluster all three routes want a key, which is new each
//! time `kin lab` starts and is in the address that it prints: `/?key=<key>`. The page gets its key in a `<meta>`, puts
//! it into the address of the stream, and into a header to act, which it may only do from its own origin. There is no
//! cookie, since a browser sends those to all ports of a machine. Without a cluster there is only the simulation, and
//! no key.
//!
//! Only processes that `kin up` started from this folder are ever touched, see [`Home::signal`].
use crate::client::{self, Client};
use crate::cluster::{check_free, Cluster, Home};
use crate::http::{error, read_first, serve};
use crate::local::random;
use crate::proof::same;
use crate::server::{asked_to_stop, Status};
use crate::{cluster, live, Result};
use axum::extract::{Request, State};
use axum::http::header::{HeaderName, HeaderValue, CACHE_CONTROL, HOST, ORIGIN, REFERRER_POLICY, X_FRAME_OPTIONS};
use axum::http::StatusCode;
use axum::middleware::{self, Next};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use futures_util::future::join_all;
use kintsugi_core::engine::Reply;
use kintsugi_core::raft::NodeId;
use kintsugi_core::rng::Rng;
use kintsugi_sim::agents::{self, TOKEN_BUDGET};
use kintsugi_sim::op::Op;
use nix::sys::signal::Signal;
use std::collections::BTreeSet;
use std::net::Ipv4Addr;
use std::path::PathBuf;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};
use tokio::fs;
use tokio::net::TcpListener;
use tokio::sync::{oneshot, Mutex, Notify};
use tokio::time::sleep;

const KEY: HeaderName = HeaderName::from_static("x-kintsugi-key");
const LOCKED: &str = "<!DOCTYPE html><title>kin lab</title><p>This page needs a key. Open the address that <code>kin \
                      lab</code> printed when it started. Each start makes a new one.</p>";
/// For one node, which is on this machine.
const ANSWER: Duration = Duration::from_secs(1);
/// For the whole cluster, which may be choosing a leader.
const PATIENCE: Duration = Duration::from_secs(5);
/// For a node to read its journal.
const START: Duration = Duration::from_secs(20);

pub async fn main(home: &Home, page: PathBuf, port: u16) -> Result<()> {
    fs::metadata(&page).await.map_err(|e| {
        let page = page.display();
        format!(
            "{page}: {e}. Build the page as README.md says, and start this in the folder of the \
                 repository, or give --page"
        )
    })?;
    let mut router = Router::new();
    let mut address = String::new();
    if home.config().exists() {
        let hands = Arc::new(Hands::new(home)?);
        let locked = middleware::from_fn_with_state(hands.clone(), only_with_the_key);
        let shown = Some(hands.key.clone());
        let (token, poke) = (cluster::token(&home.token())?, hands.poke.clone());
        let live = live::router(&hands.cluster, &token, Some(home.clone()), poke);
        router = live.route("/", get(move || show(page.clone(), shown.clone()))).layer(locked);
        let act = post(act).layer(middleware::from_fn_with_state(hands.clone(), only_the_page));
        router = router.merge(read_first(Router::new().route("/v1/act", act).with_state(hands.clone())));
        println!("the page shows the cluster in {}, and can break and mend it", home.0.display());
        address = format!("/?key={}", hands.key);
    } else {
        router = router.route("/", get(move || show(page.clone(), None)));
        println!("no cluster in {}, so there is only the simulation; `kin up` starts one", home.0.display());
    }
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, port))
        .await
        .map_err(|e| format!("port {port}: {e}. --port chooses another"))?;
    println!("http://{}{address}", listener.local_addr()?);
    tokio::select! {
        never = serve(listener, router.layer(middleware::from_fn(only_here))) => match never {},
        () = asked_to_stop() => Ok(()),
    }
}

/// Read every time, so that a rebuilt page shows up on reload.
async fn show(page: PathBuf, key: Option<String>) -> Response {
    let text = match fs::read_to_string(&page).await {
        Ok(text) => text,
        Err(e) => return (StatusCode::NOT_FOUND, format!("{}: {e}", page.display())).into_response(),
    };
    // Without this line the page never asks for a real cluster.
    let text = match key {
        Some(key) => text.replacen("</head>", &format!("<meta name=\"kin-lab\" content=\"{key}\">\n</head>"), 1),
        None => text,
    };
    Html(text).into_response()
}

fn header(request: &Request, name: HeaderName) -> &str {
    request.headers().get(name).and_then(|h| h.to_str().ok()).unwrap_or_default()
}

/// A foreign name that somebody pointed at 127.0.0.1 is not ours.
async fn only_here(request: Request, next: Next) -> Response {
    let host = header(&request, HOST);
    let name = host.rsplit_once(':').map_or(host, |(name, _)| name);
    let mut answer = if matches!(name, "127.0.0.1" | "localhost") {
        next.run(request).await
    } else {
        StatusCode::FORBIDDEN.into_response()
    };
    // The address has the key in it, so it is not told to other pages, and no copy of the page is kept.
    for (name, value) in [(CACHE_CONTROL, "no-store"), (X_FRAME_OPTIONS, "DENY"), (REFERRER_POLICY, "no-referrer")] {
        answer.headers_mut().insert(name, HeaderValue::from_static(value));
    }
    answer
}

async fn only_with_the_key(State(hands): State<Arc<Hands>>, request: Request, next: Next) -> Response {
    let mut query = request.uri().query().unwrap_or_default().split('&');
    let given = query.find_map(|part| part.strip_prefix("key=")).unwrap_or_default();
    if same(given.as_bytes(), hands.key.as_bytes()) {
        next.run(request).await
    } else {
        (StatusCode::FORBIDDEN, Html(LOCKED)).into_response()
    }
}

async fn only_the_page(State(hands): State<Arc<Hands>>, request: Request, next: Next) -> Response {
    let at_home = header(&request, ORIGIN) == format!("http://{}", header(&request, HOST));
    if at_home && same(header(&request, KEY).as_bytes(), hands.key.as_bytes()) {
        next.run(request).await
    } else {
        error(StatusCode::FORBIDDEN, "only the page that kin lab serves may do this. If it is this one, reload it")
    }
}

async fn act(State(hands): State<Arc<Hands>>, Json(op): Json<Op>) -> Response {
    let done = hands.act(op).await;
    hands.poke.notify_one();
    match done {
        Ok(()) => Json(()).into_response(),
        Err(why) => {
            let unsure = matches!(why.downcast_ref(), Some(client::Error::Unavailable(_)));
            error(if unsure { StatusCode::GATEWAY_TIMEOUT } else { StatusCode::CONFLICT }, &why.to_string())
        }
    }
}

/// What the page does to the cluster.
struct Hands {
    home: Home,
    cluster: Cluster,
    key: String,
    /// For requests to single nodes.
    nodes: Client,
    /// For the cluster as a whole, one request at a time.
    client: Mutex<Client>,
    /// Tells the watcher that something happened.
    poke: Arc<Notify>,
}

/// The page counts nodes from 0.
fn real(node: NodeId) -> NodeId {
    node.saturating_add(1)
}

impl Hands {
    fn new(home: &Home) -> Result<Hands> {
        let (cluster, token) = (home.load()?, cluster::token(&home.token())?);
        Ok(Hands {
            home: home.clone(),
            key: format!("{:016x}{:016x}", random()?, random()?),
            nodes: Client::new(&cluster, &token),
            client: Mutex::new(Client::new(&cluster, &token).patience(PATIENCE)),
            poke: Arc::default(),
            cluster,
        })
    }

    /// Asking for what is so already is fine.
    async fn act(&self, op: Op) -> Result<()> {
        match op {
            Op::CrashNode { node, torn: false } => self.kill(real(node)).await,
            Op::RestartNode { node } => self.mend(real(node)).await,
            Op::Partition { groups } => {
                let side = |id| groups.iter().position(|g| g.iter().any(|n| real(*n) == id));
                self.cut(|id, other| side(id).is_none() || side(id) != side(other)).await
            }
            Op::Heal => self.cut(|_, _| false).await,
            // Until somebody wakes it, however long that takes.
            Op::PauseWorker { worker, .. } => match self.home.signal(&format!("worker{worker}"), Signal::SIGSTOP)? {
                true => Ok(()),
                false => Err(format!("worker {worker} is gone").into()),
            },
            Op::RestartWorker { worker } => match self.home.signal(&format!("worker{worker}"), Signal::SIGCONT)? {
                true => Ok(()),
                // It may need a model that only `kin up` was told about.
                false => Err(format!("worker {worker} is gone. `kin up` starts it again").into()),
            },
            Op::Submit { agent, input } => {
                let input = match input.as_str() {
                    "" => agents::payable_input(&agent, &mut Rng::new(random()?)).ok_or("there is no such agent")?,
                    _ => input,
                };
                let key = format!("lab-{:016x}", random()?);
                self.client.lock().await.submit(&key, &agent, &input, TOKEN_BUDGET).await?;
                Ok(())
            }
            Op::Signal { run, name, payload } => match self.client.lock().await.signal(run, &name, &payload).await? {
                Reply::Ok => Ok(()),
                _ => Err(format!("run {run} is over").into()),
            },
            _ => Err("only the simulation can do that".into()),
        }
    }

    async fn kill(&self, id: NodeId) -> Result<()> {
        let name = format!("node{id}");
        let deadline = Instant::now() + ANSWER;
        while self.home.signal(&name, Signal::SIGKILL)? {
            if Instant::now() > deadline {
                return Err(format!("{name} survives kill -9").into());
            }
            sleep(Duration::from_millis(5)).await;
        }
        Ok(())
    }

    /// Starts the node again, with whatever is on its disk, and returns when it has read that.
    async fn mend(&self, id: NodeId) -> Result<()> {
        self.cluster.member(id)?;
        let name = format!("node{id}");
        let mut child = {
            let locked = self.home.try_lock()?.ok_or("`kin up` or `kin down` is at work, so try again in a moment")?;
            if self.home.processes()?.iter().any(|(n, pid)| *n == name && pid.is_some()) {
                return Ok(());
            }
            check_free(&self.cluster.addresses(&name))?;
            locked.launch(&name, &["node".into(), id.to_string()])?
        };
        let (tell, mut ended) = oneshot::channel();
        // It outlives us, but if it ends first, somebody has to notice.
        thread::spawn(move || {
            let _ = child.wait();
            let _ = tell.send(());
        });
        let deadline = Instant::now() + START;
        while self.nodes.status(id, ANSWER).await.is_err() {
            if ended.try_recv().is_ok() || Instant::now() > deadline {
                return Err(format!("{name} does not come up: {}", self.home.last_words(&name)).into());
            }
            sleep(Duration::from_millis(20)).await;
        }
        // The network is still cut, but a node that starts does not know.
        let refuses = other_side(id, &self.statuses().await);
        if !refuses.is_empty() {
            self.nodes.refuse(id, &refuses, ANSWER).await?;
        }
        Ok(())
    }

    /// Those that answer.
    async fn statuses(&self) -> Vec<(NodeId, Status)> {
        let ask = |id| async move { Some((id, self.nodes.status(id, ANSWER).await.ok()?)) };
        join_all(self.cluster.nodes.iter().map(|m| ask(m.id))).await.into_iter().flatten().collect()
    }

    /// Tells every node that is up whom to refuse.
    async fn cut(&self, apart: impl Fn(NodeId, NodeId) -> bool) -> Result<()> {
        let all: Vec<NodeId> = self.cluster.nodes.iter().map(|m| m.id).collect();
        let up = self.statuses().await;
        let told = up.iter().map(|(id, _)| {
            let others: Vec<NodeId> = all.iter().copied().filter(|other| other != id && apart(*id, *other)).collect();
            async move { self.nodes.refuse(*id, &others, ANSWER).await }
        });
        join_all(told).await.into_iter().collect::<Result<(), _>>()?;
        Ok(())
    }
}

/// Whom a node has to refuse to be on the same side of a cut as before: all who refuse it, and all whom its own
/// side refuses.
fn other_side(id: NodeId, up: &[(NodeId, Status)]) -> Vec<NodeId> {
    let mut far = BTreeSet::new();
    for (other, status) in up.iter().filter(|(other, _)| *other != id) {
        if status.refuses.contains(&id) {
            far.insert(*other);
        } else {
            far.extend(&status.refuses);
        }
    }
    far.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 1 and 2 against 3, 4 and 5; 1 and 3 are broken and come back one after the other.
    #[test]
    fn a_node_comes_back_on_its_own_side_of_the_cut() {
        let refuses = |id, refuses: &[NodeId]| (id, Status { refuses: refuses.into(), ..Status::default() });
        let mut up = vec![refuses(2, &[3, 4, 5]), refuses(4, &[1, 2]), refuses(5, &[1, 2])];
        assert_eq!(other_side(1, &up), [3, 4, 5]);
        up.push(refuses(1, &[3, 4, 5]));
        assert_eq!(other_side(3, &up), [1, 2]);
        assert!(other_side(3, &[refuses(1, &[]), refuses(3, &[])]).is_empty());
    }
}
