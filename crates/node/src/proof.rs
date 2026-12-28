//! How the processes of a cluster show that they know its token, without telling it. The token itself must not travel:
//! once a node is dead, any user of the machine can listen on its port and is sent whatever was meant for the node.
//!
//! A request of [`Caller`] has the header `authorization: Proof <time>.<random number>.<hash of the body>.<seal>`. The
//! seal is an HMAC-SHA-256 whose key is the token. It covers the rest of the header, who is meant ([`node`] or
//! [`LEDGER`]), the method and the path. So the request counts once, only there, and only for about a minute.
//!
//! The answer has a seal too, over that of the request, or a listener could play the leader and hand out work. What
//! requests and answers say is not encrypted.
//!
//! Nodes among themselves do the same when they connect, see [`crate::wire`].
use crate::client::reason;
use crate::local::random;
use axum::body::{to_bytes, Body, Bytes, HttpBody};
use axum::extract::Request;
use axum::http::header::{HeaderMap, HeaderName, HeaderValue, AUTHORIZATION, CONTENT_TYPE, LOCATION};
use axum::http::{Method, StatusCode};
use axum::response::Response;
use hmac::{Hmac, KeyInit, Mac};
use kintsugi_core::engine::Millis;
use kintsugi_core::raft::NodeId;
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::fmt::Write;
use std::io;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub type Seal = [u8; 32];

/// How far two clocks may be apart, and how late a request may arrive.
const FRESH_MS: Millis = 60_000;
const ANSWER: HeaderName = HeaderName::from_static("x-kintsugi-proof");
pub const LEDGER: &str = "ledger";

/// The name by which a request means this node.
pub fn node(id: NodeId) -> String {
    format!("node {id}")
}

/// `what` keeps a seal for one purpose from being used for another.
pub fn seal(token: &str, what: &str, parts: &[&[u8]]) -> Seal {
    let mut mac = Hmac::<Sha256>::new_from_slice(token.as_bytes()).expect("a key may have any length");
    for part in [what.as_bytes()].iter().chain(parts) {
        // With the lengths, no two lists of parts look alike.
        mac.update(&(part.len() as u64).to_le_bytes());
        mac.update(part);
    }
    mac.finalize().into_bytes().into()
}

/// Takes as long for a near miss as for a far one.
pub fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0, |diff, (a, b)| diff | (a ^ b)) == 0
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().fold(String::new(), |mut text, byte| {
        let _ = write!(text, "{byte:02x}");
        text
    })
}

fn now() -> Millis {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as Millis
}

/// Over a request; `stamp` is the header without the seal.
fn request_seal(token: &str, to: &str, method: &Method, path: &str, stamp: &str) -> Seal {
    seal(token, "request", &[to, method.as_str(), path, stamp].map(str::as_bytes))
}

fn answer_seal(token: &str, asked: &Seal, status: StatusCode, headers: &HeaderMap, body: &[u8]) -> Seal {
    let location = headers.get(LOCATION).map_or(&b""[..], HeaderValue::as_bytes);
    seal(token, "answer", &[asked, status.as_str().as_bytes(), location, body])
}

/// The side that answers.
pub struct Door {
    token: String,
    /// Who we are, as the requests to us have it.
    me: String,
    /// Requests that would still be fresh.
    seen: Mutex<BTreeSet<(Millis, Seal)>>,
}

/// A request by somebody who knows the token.
pub struct Shown {
    time: Millis,
    seal: Seal,
    body: String,
}

impl Shown {
    pub fn is_for(&self, body: &[u8]) -> bool {
        self.body == hex(&Sha256::digest(body))
    }
}

impl Door {
    pub fn new(token: &str, me: &str) -> Door {
        Door { token: token.to_owned(), me: me.to_owned(), seen: Mutex::default() }
    }

    /// Did the caller send the token itself?
    pub fn hears_token(&self, request: &Request) -> bool {
        let given = request.headers().get(AUTHORIZATION).and_then(|v| v.as_bytes().strip_prefix(b"Bearer "));
        given.is_some_and(|given| same(given, self.token.as_bytes()))
    }

    /// `None`: no proof, or not one for us.
    pub fn look(&self, request: &Request) -> Option<Shown> {
        let given = request.headers().get(AUTHORIZATION)?.to_str().ok()?.strip_prefix("Proof ")?;
        let (stamp, given) = given.rsplit_once('.')?;
        let path = request.uri().path_and_query()?.as_str();
        let seal = request_seal(&self.token, &self.me, request.method(), path, stamp);
        if !same(hex(&seal).as_bytes(), given.as_bytes()) {
            return None;
        }
        let mut parts = stamp.split('.');
        let (time, _number, body) = (parts.next()?.parse().ok()?, parts.next()?, parts.next()?.to_owned());
        Some(Shown { time, seal, body })
    }

    /// `Err`: why this request does not count, or not any more.
    pub fn admit(&self, shown: &Shown) -> Result<(), String> {
        let now = now();
        let apart = now.abs_diff(shown.time);
        if apart > FRESH_MS {
            let (apart, most) = (apart / 1000, FRESH_MS / 1000);
            return Err(format!(
                "the clocks of the caller and of this process differ by {apart} s, or the request took that long. At \
                 most {most} s are allowed"
            ));
        }
        let mut seen = self.seen.lock().expect("nobody panics with this lock");
        while seen.first().is_some_and(|(time, _)| time + FRESH_MS < now) {
            seen.pop_first();
        }
        let is_new = seen.insert((shown.time, shown.seal));
        if is_new {
            Ok(())
        } else {
            Err("this very request was here before".into())
        }
    }

    /// Seals the answer. A stream has no end that we could wait for, so it goes out as it is.
    pub async fn sign(&self, shown: &Shown, answer: Response) -> Response {
        if answer.body().size_hint().exact().is_none() {
            return answer;
        }
        let (mut head, body) = answer.into_parts();
        let body = to_bytes(body, usize::MAX).await.expect("it is in memory already");
        let seal = answer_seal(&self.token, &shown.seal, head.status, &head.headers, &body);
        head.headers.insert(ANSWER, HeaderValue::from_str(&hex(&seal)).expect("hex"));
        Response::from_parts(head, Body::from(body))
    }
}

/// The side that asks.
#[derive(Clone)]
pub struct Caller {
    http: reqwest::Client,
    token: Arc<str>,
}

/// From whom we asked, and nobody else.
#[derive(Debug)]
pub struct Said {
    pub status: StatusCode,
    pub location: String,
    pub body: Bytes,
}

#[derive(Debug)]
pub enum Silence {
    /// The request never got there.
    Unreachable(String),
    /// It may have been carried out.
    Lost(String),
    /// Somebody turned us away without a proof: the token or the version of `kin` is another one, or it is a stranger.
    Turned(String),
}

impl Said {
    /// What went wrong, without the JSON around it.
    pub fn error(&self) -> String {
        let error = |v: serde_json::Value| v["error"].as_str().map(str::to_owned);
        let text = || String::from_utf8_lossy(&self.body).into_owned();
        serde_json::from_slice(&self.body).ok().and_then(error).unwrap_or_else(text)
    }
}

impl Silence {
    pub fn why(self) -> String {
        let (Silence::Unreachable(why) | Silence::Lost(why) | Silence::Turned(why)) = self;
        why
    }
}

impl Caller {
    pub fn new(http: reqwest::Client, token: &str) -> Caller {
        Caller { http, token: token.into() }
    }

    /// Asks once. `to` is who has to be behind `address`.
    pub async fn ask(
        &self,
        to: &str,
        address: &str,
        (method, path): (Method, &str),
        body: Vec<u8>,
        timeout: Duration,
    ) -> Result<Said, Silence> {
        let number = || Ok::<_, io::Error>(format!("{:016x}{:016x}", random()?, random()?));
        let number = number().map_err(|e| Silence::Unreachable(e.to_string()))?;
        let stamp = format!("{}.{number}.{}", now(), hex(&Sha256::digest(&body)));
        let seal = request_seal(&self.token, to, &method, path, &stamp);
        let request = self.http.request(method, format!("http://{address}{path}")).timeout(timeout);
        let request = request.header(AUTHORIZATION, format!("Proof {stamp}.{}", hex(&seal)));
        let lost = |e: reqwest::Error| {
            let why = reason(&e);
            if e.is_connect() {
                Silence::Unreachable(why)
            } else {
                Silence::Lost(why)
            }
        };
        let answer = request.header(CONTENT_TYPE, "application/json").body(body).send().await.map_err(lost)?;
        let (status, headers) = (answer.status(), answer.headers().clone());
        let body = answer.bytes().await.map_err(lost)?;
        let given = headers.get(ANSWER).map_or(&b""[..], HeaderValue::as_bytes);
        if same(given, hex(&answer_seal(&self.token, &seal, status, &headers, &body)).as_bytes()) {
            let location = headers.get(LOCATION).and_then(|v| v.to_str().ok()).unwrap_or_default().to_owned();
            return Ok(Said { status, location, body });
        }
        Err(match status {
            StatusCode::UNAUTHORIZED => Silence::Turned("wrong token, or another version of kin".into()),
            _ => Silence::Lost("whoever answers there does not know the token of the cluster".into()),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOKEN: &str = "secret";

    /// As `Caller` sends it.
    fn request(to: &str, method: Method, path: &str, body: &str, time: Millis) -> Request {
        let stamp = format!("{time}.{:016x}.{}", random().unwrap(), hex(&Sha256::digest(body)));
        let seal = hex(&request_seal(TOKEN, to, &method, path, &stamp));
        let request =
            Request::builder().method(method).uri(path).header(AUTHORIZATION, format!("Proof {stamp}.{seal}"));
        request.body(Body::empty()).unwrap()
    }

    #[test]
    fn a_seal_tells_its_parts_and_its_purpose_apart() {
        assert_ne!(seal("t", "a", &[b"bc", b"d"]), seal("t", "a", &[b"b", b"cd"]));
        assert_ne!(seal("t", "a", &[b"b"]), seal("t", "ab", &[]));
    }

    #[test]
    fn a_request_counts_once_and_only_where_it_was_meant_to_go() {
        let door = Door::new(TOKEN, "node 3");
        let good = request("node 3", Method::POST, "/v1/call", "{}", now());
        let shown = door.look(&good).unwrap();
        assert!(shown.is_for(b"{}") && !shown.is_for(b"[]"));
        door.admit(&shown).unwrap();
        assert!(door.admit(&door.look(&good).unwrap()).unwrap_err().contains("before"));
        // The same words at another time are another request.
        door.admit(&door.look(&request("node 3", Method::POST, "/v1/call", "{}", now())).unwrap()).unwrap();

        assert!(Door::new(TOKEN, "node 1").look(&good).is_none(), "meant for another node");
        assert!(Door::new("other", "node 3").look(&good).is_none(), "another cluster");
        let changed = |change: fn(&mut Request)| {
            let mut request = request("node 3", Method::POST, "/v1/call", "{}", now());
            change(&mut request);
            door.look(&request).is_none()
        };
        assert!(changed(|r| *r.method_mut() = Method::GET));
        assert!(changed(|r| *r.uri_mut() = "/v1/refuse".parse().unwrap()));
        assert!(changed(|r| *r.uri_mut() = "/v1/call?digest=true".parse().unwrap()));
        assert!(changed(|r| {
            let later = r.headers()[AUTHORIZATION].to_str().unwrap().replacen("Proof 1", "Proof 2", 1);
            r.headers_mut().insert(AUTHORIZATION, later.parse().unwrap());
        }));
        assert!(changed(|r| drop(r.headers_mut().remove(AUTHORIZATION))));
    }

    #[test]
    fn clocks_that_differ_too_much_are_named_and_old_requests_forgotten() {
        let door = Door::new(TOKEN, "ledger");
        let at = |time| door.admit(&door.look(&request("ledger", Method::GET, "/audit", "", time)).unwrap());
        for time in [now() - FRESH_MS - 15_000, now() + FRESH_MS + 15_900] {
            let why = at(time).unwrap_err();
            assert!(why.contains("differ by 75 s") && why.contains("At most 60 s"), "{why}");
        }
        for time in [now() - FRESH_MS + 10_000, now() + FRESH_MS - 10_000] {
            at(time).unwrap();
        }
        // Nothing is remembered for longer than it could come back.
        door.seen.lock().unwrap().insert((now() - FRESH_MS - 1, [0; 32]));
        at(now()).unwrap();
        assert_eq!(door.seen.lock().unwrap().len(), 3);
    }
}
