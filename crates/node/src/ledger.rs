//! The outside world for the torture test: a bank and a mail office in a process of their own. The test calls
//! Kintsugi correct on the strength of this file, so it is kept simple. Every event is one checksummed line of
//! JSON, fsynced before it is answered, and memory is only what replaying the lines gives.
//!
//! | call | does |
//! |---|---|
//! | `POST /bank/open` | gives a new account its money; repeating it is harmless |
//! | `POST /bank/transfer` | moves money once per `key` and repeats its first answer, a refusal included |
//! | `POST /mail/send` | sends, **again if asked again**, unless `key` was fenced by a newer epoch |
//! | `POST /mail/fence` | refuses `key` from older epochs from now on, and says whether it was sent before |
//! | `GET /` | nothing, which says that the ledger has read its file |
//! | `GET /audit` | everything that ever happened, in order, and the balances |
//!
//! All of them want a proof that the caller knows the token of the cluster, see [`crate::proof`], or the token itself
//! as `authorization: Bearer <token>`: step keys such as `r1/s0` repeat in every cluster, and one must not find the
//! answers of another.
//!
//! Status 409: fenced off. 422: the request contradicts an earlier one. 503: the disk failed, and the process ends.
use crate::crc::crc32c;
use crate::http;
use crate::local::random;
use crate::proof::{Caller, LEDGER};
use axum::extract::{Request, State};
use axum::http::{Method, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use kintsugi_core::engine::Epoch;
use kintsugi_core::rng::Rng;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::sync::Notify;
use tokio::time::sleep;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Opening {
    pub account: String,
    pub cents: u64,
}

/// The receiving account is created if need be.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Transfer {
    pub key: String,
    pub from: String,
    pub to: String,
    pub cents: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Mail {
    pub key: String,
    pub epoch: Epoch,
    pub to: String,
    pub body: String,
}

/// A fence at epoch `e` does not stop a request of epoch `e` that is still on its way. So a worker whose own
/// send timed out must not fence and send again; it has to leave that to the next epoch.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Fence {
    pub key: String,
    pub epoch: Epoch,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum Event {
    Opened(Opening),
    /// `Ok(id)`: money moved. `Err(why)`: it did not, and never will under this key.
    Transfer {
        #[serde(flatten)]
        order: Transfer,
        result: Result<String, String>,
    },
    Mailed(Mail),
    Fenced(Fence),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Line {
    /// 1, 2, 3, ...
    pub seq: u64,
    #[serde(flatten)]
    pub event: Event,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransferReply {
    pub result: Result<String, String>,
    /// Answered from memory; nothing moved this time.
    pub replayed: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MailReply {
    pub id: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FenceReply {
    /// Id of the first mail sent under this key. `None`: not sent, and no older epoch can send it any more.
    pub happened: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Audit {
    pub lines: Vec<Line>,
    pub balances: BTreeMap<String, u64>,
    /// Requests since the start of this process that were answered from memory or fenced off.
    pub absorbed: u64,
    /// Those of them that were for the mail office.
    #[serde(default)]
    pub absorbed_mail: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// `key` belongs to this newer epoch now.
    Fenced { by: Epoch },
    /// The request contradicts an earlier one, or makes no sense.
    Invalid(&'static str),
    /// A write failed. What is on disk is unknown, so nothing is answered until a restart reads it back.
    Broken,
}

impl IntoResponse for Refusal {
    fn into_response(self) -> Response {
        let (status, error) = match self {
            Refusal::Fenced { by } => (StatusCode::CONFLICT, format!("fenced off by epoch {by}")),
            Refusal::Invalid(why) => (StatusCode::UNPROCESSABLE_ENTITY, why.to_owned()),
            Refusal::Broken => (StatusCode::SERVICE_UNAVAILABLE, "the ledger could not write".to_owned()),
        };
        (status, Json(serde_json::json!({ "error": error }))).into_response()
    }
}

/// What is known about one mail key.
#[derive(Default)]
struct Letter {
    fence: Epoch,
    first: Option<String>,
}

#[derive(Default)]
struct Books {
    /// Takes every transfer for a new one. See [`Ledger::open_forgetful`].
    forgetful: bool,
    lines: Vec<Line>,
    balances: BTreeMap<String, u64>,
    opened: HashMap<String, u64>,
    transfers: HashMap<String, (Transfer, Result<String, String>)>,
    letters: HashMap<String, Letter>,
}

impl Books {
    /// The only way anything changes. `None` if the event does not add up.
    fn apply(&mut self, line: Line) -> Option<()> {
        if line.seq != self.next_seq() {
            return None;
        }
        match &line.event {
            Event::Opened(Opening { account, cents }) => {
                self.opened.values().try_fold(*cents, |sum, c| sum.checked_add(*c))?;
                if self.balances.insert(account.clone(), *cents).is_some() {
                    return None;
                }
                self.opened.insert(account.clone(), *cents);
            }
            Event::Transfer { order, result } => {
                if result.is_ok() {
                    let from = self.balances.get_mut(&order.from)?;
                    *from = from.checked_sub(order.cents)?;
                    *self.balances.entry(order.to.clone()).or_default() += order.cents;
                }
                let known = self.transfers.insert(order.key.clone(), (order.clone(), result.clone())).is_some();
                if known && !self.forgetful {
                    return None;
                }
            }
            Event::Mailed(mail) => {
                let letter = self.letters.entry(mail.key.clone()).or_default();
                if mail.epoch < letter.fence {
                    return None;
                }
                letter.first.get_or_insert(format!("m{}", line.seq));
            }
            Event::Fenced(fence) => {
                let letter = self.letters.entry(fence.key.clone()).or_default();
                if fence.epoch <= letter.fence {
                    return None;
                }
                letter.fence = fence.epoch;
            }
        }
        self.lines.push(line);
        Some(())
    }

    fn next_seq(&self) -> u64 {
        self.lines.len() as u64 + 1
    }
}

pub struct Ledger {
    file: File,
    books: Books,
    absorbed: u64,
    absorbed_mail: u64,
    /// The write that failed.
    broken: Option<String>,
}

impl Ledger {
    /// Opens or creates the ledger file, and replays it. A last line without its end was never answered and is
    /// cut; anything else that is wrong is an error.
    pub fn open(path: impl AsRef<Path>) -> io::Result<Ledger> {
        Ledger::read(path.as_ref(), Books::default())
    }

    /// A ledger that does not deduplicate transfers. `kin torture` has to fail with it, or its audit is worthless.
    pub fn open_forgetful(path: impl AsRef<Path>) -> io::Result<Ledger> {
        Ledger::read(path.as_ref(), Books { forgetful: true, ..Books::default() })
    }

    fn read(path: &Path, mut books: Books) -> io::Result<Ledger> {
        let path = std::path::absolute(path)?;
        let mut file = OpenOptions::new().create(true).read(true).append(true).open(&path)?;
        file.try_lock()?;
        let mut data = Vec::new();
        file.read_to_end(&mut data)?;

        let whole = data.iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1);
        let bad = |n: u64| io::Error::new(io::ErrorKind::InvalidData, format!("{}:{n}: damaged", path.display()));
        for text in data[..whole].split_inclusive(|&b| b == b'\n') {
            let n = books.next_seq();
            parse(&text[..text.len() - 1]).and_then(|line| books.apply(line)).ok_or_else(|| bad(n))?;
        }
        if let Some((_, tail)) = data[whole..].split_last() {
            if parse(tail).is_some() {
                return Err(bad(books.next_seq())); // a whole line whose newline has rotted
            }
        }
        // What was read may still be in the page cache only.
        file.set_len(whole as u64)?;
        file.sync_all()?;
        path.parent().map_or(Ok(()), |dir| File::open(dir)?.sync_all())?;
        Ok(Ledger { file, books, absorbed: 0, absorbed_mail: 0, broken: None })
    }

    pub fn open_account(&mut self, opening: Opening) -> Result<(), Refusal> {
        self.usable()?;
        match self.books.opened.get(&opening.account) {
            Some(cents) if *cents == opening.cents => return Ok(()),
            None if !self.books.balances.contains_key(&opening.account) => {}
            _ => return Err(Refusal::Invalid("the account exists")),
        }
        let supply = self.books.opened.values().map(|&c| c as u128).sum::<u128>() + opening.cents as u128;
        if supply > u64::MAX as u128 {
            return Err(Refusal::Invalid("more money than there can be"));
        }
        self.record(Event::Opened(opening)).map(drop)
    }

    pub fn transfer(&mut self, order: Transfer) -> Result<TransferReply, Refusal> {
        self.usable()?;
        if order.key.is_empty() {
            return Err(Refusal::Invalid("a transfer needs a key"));
        }
        if let Some((first, result)) = self.books.transfers.get(&order.key).filter(|_| !self.books.forgetful) {
            if *first != order {
                return Err(Refusal::Invalid("the key was used for a different transfer"));
            }
            self.absorbed += 1;
            return Ok(TransferReply { result: result.clone(), replayed: true });
        }
        let result = match self.books.balances.get(&order.from) {
            None => Err("no such account".to_owned()),
            Some(balance) if *balance < order.cents => Err("insufficient funds".to_owned()),
            Some(_) => Ok(format!("t{}", self.books.next_seq())),
        };
        self.record(Event::Transfer { order, result: result.clone() })?;
        Ok(TransferReply { result, replayed: false })
    }

    /// Does not deduplicate: asked twice, it sends twice, and the audit shows both.
    pub fn send(&mut self, mail: Mail) -> Result<MailReply, Refusal> {
        self.admit(&mail.key, mail.epoch)?;
        let seq = self.record(Event::Mailed(mail))?;
        Ok(MailReply { id: format!("m{seq}") })
    }

    pub fn fence(&mut self, fence: Fence) -> Result<FenceReply, Refusal> {
        if self.admit(&fence.key, fence.epoch)? < fence.epoch {
            self.record(Event::Fenced(fence.clone()))?;
        }
        Ok(FenceReply { happened: self.books.letters.get(&fence.key).and_then(|l| l.first.clone()) })
    }

    pub fn audit(&self) -> Result<Audit, Refusal> {
        self.usable()?;
        let Books { lines, balances, .. } = &self.books;
        let (absorbed, absorbed_mail) = (self.absorbed, self.absorbed_mail);
        Ok(Audit { lines: lines.clone(), balances: balances.clone(), absorbed, absorbed_mail })
    }

    /// Refuses epochs older than the fence, and returns the fence.
    fn admit(&mut self, key: &str, epoch: Epoch) -> Result<Epoch, Refusal> {
        self.usable()?;
        if key.is_empty() {
            return Err(Refusal::Invalid("mail needs a key"));
        }
        let by = self.books.letters.get(key).map_or(0, |l| l.fence);
        if epoch < by {
            self.absorbed += 1;
            self.absorbed_mail += 1;
            return Err(Refusal::Fenced { by });
        }
        Ok(by)
    }

    fn usable(&self) -> Result<(), Refusal> {
        if self.broken.is_some() {
            Err(Refusal::Broken)
        } else {
            Ok(())
        }
    }

    /// Durable first, visible second. Returns the number of the line.
    fn record(&mut self, event: Event) -> Result<u64, Refusal> {
        let line = Line { seq: self.books.next_seq(), event };
        let seq = line.seq;
        let text = print(&line);
        if let Err(e) = self.file.write_all(text.as_bytes()).and_then(|()| self.file.sync_data()) {
            self.broken = Some(e.to_string());
            return Err(Refusal::Broken);
        }
        self.books.apply(line).expect("checked before it was written");
        Ok(seq)
    }
}

fn print(line: &Line) -> String {
    let json = serde_json::to_string(line).expect("plain data");
    format!("{:08x} {json}\n", crc32c(0, json.as_bytes()))
}

fn parse(text: &[u8]) -> Option<Line> {
    let (crc, json) = text.split_at_checked(9)?;
    let intact = crc == format!("{:08x} ", crc32c(0, json)).as_bytes();
    if intact {
        serde_json::from_slice(json).ok()
    } else {
        None
    }
}

struct Desk {
    ledger: Mutex<Ledger>,
    /// Told when a write has failed.
    broken: Notify,
}

type Shared = State<Arc<Desk>>;
type Answer<T> = Result<Json<T>, Refusal>;

/// Serves until a write fails, and returns why. What is on disk then only opening the file again can tell, so the
/// process has to end. Answers up to `slow_ms` later than it acts.
pub async fn serve(listener: TcpListener, ledger: Ledger, token: &str, slow_ms: u64) -> io::Error {
    let desk = Arc::new(Desk { ledger: Mutex::new(ledger), broken: Notify::new() });
    let rng = match random() {
        Ok(seed) => Arc::new(Mutex::new(Rng::new(seed))),
        Err(e) => return e,
    };
    // The effect has happened and the caller does not know: the moment that matters.
    let answer_late = move |request: Request, next: Next| {
        let rng = rng.clone();
        async move {
            let response = next.run(request).await;
            let pause = rng.lock().expect("no panics in here").range(0, slow_ms);
            sleep(Duration::from_millis(pause)).await;
            response
        }
    };
    let router = Router::new()
        .route("/bank/open", post(|s: Shared, Json(b): Json<_>| run(s, |l| l.open_account(b))))
        .route("/bank/transfer", post(|s: Shared, Json(b): Json<_>| run(s, |l| l.transfer(b))))
        .route("/mail/send", post(|s: Shared, Json(b): Json<_>| run(s, |l| l.send(b))))
        .route("/mail/fence", post(|s: Shared, Json(b): Json<_>| run(s, |l| l.fence(b))))
        .route("/", get(|| async {}))
        .route("/audit", get(|s: Shared| run(s, |l| l.audit())))
        .with_state(desk.clone())
        .layer(middleware::from_fn(answer_late));
    tokio::select! {
        never = http::serve(listener, http::members_only(router, token, LEDGER)) => match never {},
        () = desk.broken.notified() => {}
    }
    let ledger = desk.ledger.lock().expect("a request panicked");
    io::Error::other(format!("the ledger could not write: {}", ledger.broken.as_deref().unwrap_or_default()))
}

/// Whether the ledger at this address has read its file and is that of the cluster with this token.
pub async fn answers(address: &str, token: &str, patience: Duration) -> bool {
    let http = reqwest::Client::builder().no_proxy().build().expect("no TLS and no files involved");
    let answer = Caller::new(http, token).ask(LEDGER, address, (Method::GET, "/"), Vec::new(), patience).await;
    answer.is_ok_and(|said| said.status.is_success())
}

/// On a blocking thread, because of the fsync, and so that a caller that hangs up cannot stop it half way.
async fn run<T: Send + 'static>(
    State(desk): Shared,
    work: impl FnOnce(&mut Ledger) -> Result<T, Refusal> + Send + 'static,
) -> Answer<T> {
    let done = tokio::task::spawn_blocking(move || {
        let done = work(&mut desk.ledger.lock().expect("a request panicked"));
        if let Err(Refusal::Broken) = done {
            desk.broken.notify_one();
        }
        done
    });
    done.await.expect("a request panicked").map(Json)
}
