//! What every HTTP port of `kin` has in common: who gets in, and how long somebody who says nothing may stay.
use crate::peer::notice_death;
use crate::proof::Door;
use axum::body::{to_bytes, Body};
use axum::extract::{Request, State};
use axum::http::header::{HeaderValue, CONNECTION};
use axum::http::StatusCode;
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::{Json, Router};
use hyper::server::conn::http1;
use hyper_util::rt::{TokioIo, TokioTimer};
use hyper_util::service::TowerToHyperService;
use nix::sys::resource::{getrlimit, Resource};
use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::sync::Semaphore;
use tokio::time::{sleep, timeout};

/// How long a caller may take to send the head of a request, and how long a connection may stay open without one.
const HEAD_TIMEOUT: Duration = Duration::from_secs(5);
/// How long a caller may take for the body.
const BODY_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a caller may leave its answers lying, before somebody else gets its place.
const DEAD_AFTER: Duration = Duration::from_secs(20);
/// Bytes of one request.
pub const MAX_BODY: usize = 1 << 20;
/// Connections that are open at the same time. The rest wait in line until one ends.
const MAX_CONNECTIONS: usize = 512;

/// Serves until the process ends.
///
/// Connections never use up the descriptors of the process: a node that cannot open its snapshot file has to stop.
pub async fn serve(listener: TcpListener, router: Router) -> Infallible {
    let room = getrlimit(Resource::RLIMIT_NOFILE).map_or(MAX_CONNECTIONS, |(soft, _)| (soft / 2) as usize);
    let seats = Arc::new(Semaphore::new(room.clamp(1, MAX_CONNECTIONS)));
    let service = TowerToHyperService::new(router);
    let mut http = http1::Builder::new();
    http.timer(TokioTimer::new()).header_read_timeout(HEAD_TIMEOUT);
    loop {
        let seat = seats.clone().acquire_owned().await.expect("nobody closes it");
        let Ok((stream, _)) = listener.accept().await else {
            sleep(Duration::from_millis(50)).await; // the caller hung up already, or we are out of descriptors
            continue;
        };
        let _ = stream.set_nodelay(true);
        let _ = notice_death(&stream, DEAD_AFTER);
        let connection = http.serve_connection(TokioIo::new(stream), service.clone());
        tokio::spawn(async move {
            let _seat = seat;
            let _ = connection.await; // whatever went wrong, it is the caller who has to know
        });
    }
}

/// Lets in only those who know the token of the cluster and mean `me`, see [`crate::proof`]. The token is different for
/// every cluster, so this also keeps apart two of them that were given the same ports.
pub fn members_only(router: Router, token: &str, me: &str) -> Router {
    router.layer(middleware::from_fn_with_state(Arc::new(Door::new(token, me)), authorize))
}

/// Has the whole request before anybody works on it, so that a caller who stops in the middle holds up nobody.
pub fn read_first(router: Router) -> Router {
    router.layer(middleware::from_fn(|request, next| run(request, next, |_| true)))
}

async fn run(request: Request, next: Next, right: impl Fn(&[u8]) -> bool) -> Response {
    let (head, body) = request.into_parts();
    let mut refusal = match timeout(BODY_TIMEOUT, to_bytes(body, MAX_BODY)).await {
        Ok(Ok(body)) if right(&body) => return next.run(Request::from_parts(head, Body::from(body))).await,
        Ok(Ok(_)) => error(StatusCode::UNAUTHORIZED, "the proof is for another body"),
        // Or it hung up, and will not read this.
        Ok(Err(_)) => error(StatusCode::PAYLOAD_TOO_LARGE, "the request is too large"),
        Err(_) => error(StatusCode::REQUEST_TIMEOUT, "the rest of the request did not come; send it again"),
    };
    hang_up(&mut refusal);
    refusal
}

/// For an answer to a request that was not read to its end. Somebody who is not told would send the next one into it.
fn hang_up(response: &mut Response) {
    response.headers_mut().insert(CONNECTION, HeaderValue::from_static("close"));
}

async fn authorize(State(door): State<Arc<Door>>, request: Request, next: Next) -> Response {
    if door.hears_token(&request) {
        return run(request, next, |_| true).await;
    }
    let refuse = |why: &str| {
        let mut refusal = error(StatusCode::UNAUTHORIZED, why);
        hang_up(&mut refusal);
        refusal
    };
    let Some(shown) = door.look(&request) else {
        return refuse("a proof or a bearer token is needed, see the token file of the cluster");
    };
    let answer = match door.admit(&shown) {
        Ok(()) => run(request, next, |body| shown.is_for(body)).await,
        Err(why) => refuse(&why),
    };
    door.sign(&shown, answer).await
}

pub fn error(status: StatusCode, why: &str) -> Response {
    (status, Json(serde_json::json!({ "error": why }))).into_response()
}
