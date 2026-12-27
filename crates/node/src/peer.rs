//! Messages between nodes. Each node dials every other one and only writes on that connection; what it reads
//! comes from connections the others dialled. Raft expects messages to get lost, so nothing here waits for a
//! slow peer or repeats anything: a full queue drops the message.
//!
//! A connection whose bytes nobody confirms is given up after `DEAD_AFTER`. Left alone, TCP repeats a lost packet
//! at growing intervals, and after a cut of a minute it would look at the healed network a minute later.
//!
//! For the lab, a node can be told to refuse others: a cut network, made on purpose.
use crate::cluster::Cluster;
use crate::wire::{self, Me};
use kintsugi_core::raft::{Msg, NodeId};
use socket2::{SockRef, TcpKeepalive};
use std::collections::BTreeSet;
use std::io::{ErrorKind, Result};
use std::sync::{Arc, RwLock};
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, OwnedSemaphorePermit, Semaphore};
use tokio::time::{sleep, timeout};

/// Per peer. Appends are cumulative, so a peer that falls further behind than this catches up on newer ones.
const QUEUE: usize = 256;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(1);
const DEAD_AFTER: Duration = Duration::from_secs(3);
/// The same for systems where TCP cannot be told so. It covers one piece of a frame, not a whole snapshot.
const PIECE_TIMEOUT: Duration = Duration::from_secs(20);
const PIECE: usize = 1 << 20;
const RETRY: (Duration, Duration) = (Duration::from_millis(50), Duration::from_secs(1));
/// Connections that are open at the same time, more than any honest cluster needs.
const MAX_CONNECTIONS: usize = 64;

/// The nodes whose frames are thrown away here, in both directions. In memory only: a node that starts refuses
/// nobody.
#[derive(Clone, Default)]
pub struct Refused(Arc<RwLock<BTreeSet<NodeId>>>);

impl Refused {
    pub fn set(&self, nodes: impl IntoIterator<Item = NodeId>) {
        *self.0.write().expect("nobody panics with this lock") = nodes.into_iter().collect();
    }

    pub fn list(&self) -> Vec<NodeId> {
        self.0.read().expect("nobody panics with this lock").iter().copied().collect()
    }

    fn has(&self, node: NodeId) -> bool {
        self.0.read().expect("nobody panics with this lock").contains(&node)
    }
}

/// A message, and for a snapshot the right to be the only one on its way.
type Parcel = (Msg, Option<OwnedSemaphorePermit>);

struct Way {
    to: NodeId,
    queue: mpsc::Sender<Parcel>,
    /// Raft sends another snapshot when it hears nothing for a while. Copies of a large one would only pile up
    /// behind the first and keep the peer from everything that comes after.
    snapshot: Arc<Semaphore>,
}

/// The way out.
pub struct Peers {
    ways: Vec<Way>,
    refused: Refused,
}

impl Peers {
    pub fn connect(cluster: &Cluster, my: &Me, refused: Refused) -> Peers {
        let others = cluster.nodes.iter().filter(|m| m.id != my.id);
        let ways = others
            .map(|m| {
                let (queue, parcels) = mpsc::channel(QUEUE);
                tokio::spawn(talk(m.peer.clone(), my.clone(), m.id, parcels));
                Way { to: m.id, queue, snapshot: Arc::new(Semaphore::new(1)) }
            })
            .collect();
        Peers { ways, refused }
    }

    pub fn refused(&self) -> Vec<NodeId> {
        self.refused.list()
    }

    pub fn send(&self, to: NodeId, msg: Msg) {
        if self.refused.has(to) {
            return;
        }
        let Some(way) = self.ways.iter().find(|way| way.to == to) else { return };
        let permit = match msg {
            Msg::InstallSnapshot { .. } => match way.snapshot.clone().try_acquire_owned() {
                Ok(permit) => Some(permit),
                Err(_) => return,
            },
            _ => None,
        };
        let _ = way.queue.try_send((msg, permit));
    }
}

async fn talk(address: String, my: Me, to: NodeId, mut queue: mpsc::Receiver<Parcel>) {
    let mut pause = RETRY.0;
    while !queue.is_closed() {
        if let Ok(mut stream) = dial(&address, &my, to).await {
            pause = RETRY.0;
            // What was queued while nobody listened is out of date.
            while queue.try_recv().is_ok() {}
            while let Some((msg, _permit)) = queue.recv().await {
                if let Err(e) = post(&mut stream, &msg).await {
                    if e.kind() == ErrorKind::InvalidData {
                        eprintln!("cannot send a message to node {to}: {e}");
                    }
                    break;
                }
            }
        }
        sleep(pause).await;
        pause = (pause * 2).min(RETRY.1);
    }
}

async fn post(stream: &mut TcpStream, msg: &Msg) -> Result<()> {
    for piece in wire::encode(msg)?.chunks(PIECE) {
        timeout(PIECE_TIMEOUT, stream.write_all(piece)).await??;
    }
    Ok(())
}

/// Makes the connection end by itself when the other side is out of reach or takes nothing, also while nothing is sent.
pub(crate) fn notice_death(stream: &TcpStream, after: Duration) -> Result<()> {
    let socket = SockRef::from(stream);
    #[cfg(target_os = "linux")]
    socket.set_tcp_user_timeout(Some(after))?;
    socket.set_tcp_keepalive(&TcpKeepalive::new().with_time(after).with_interval(after))
}

async fn dial(address: &str, my: &Me, to: NodeId) -> Result<TcpStream> {
    let mut stream = timeout(CONNECT_TIMEOUT, TcpStream::connect(address)).await??;
    stream.set_nodelay(true)?;
    notice_death(&stream, DEAD_AFTER)?;
    wire::dial(&mut stream, my, to).await?;
    Ok(stream)
}

/// The way in. Never returns.
pub async fn listen(listener: TcpListener, my: Me, inbox: mpsc::Sender<(NodeId, Msg)>, refused: Refused) {
    let my = Arc::new(my);
    let room = Arc::new(Semaphore::new(MAX_CONNECTIONS));
    loop {
        let Ok(seat) = room.clone().acquire_owned().await else { return };
        // Fails when the caller hung up already, or when we are out of descriptors and have to wait for some.
        let Ok((mut stream, _)) = listener.accept().await else {
            sleep(RETRY.0).await;
            continue;
        };
        let (my, inbox, refused) = (my.clone(), inbox.clone(), refused.clone());
        tokio::spawn(async move {
            let _seat = seat;
            if let Err(e) = hear(&mut stream, &my, inbox, refused).await {
                if e.kind() == ErrorKind::InvalidData {
                    eprintln!("dropped a connection to the peer port: {e}");
                }
            }
        });
    }
}

async fn hear(stream: &mut TcpStream, my: &Me, inbox: mpsc::Sender<(NodeId, Msg)>, refused: Refused) -> Result<()> {
    notice_death(stream, DEAD_AFTER)?;
    let from = wire::accept(stream, my).await?;
    while let Some(msg) = wire::read_frame(stream, wire::MAX_FRAME).await? {
        if !refused.has(from) && inbox.send((from, msg)).await.is_err() {
            break;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cluster;
    use kintsugi_core::engine::Engine;
    use kintsugi_core::raft::Snapshot;
    use tokio::time::Instant;

    fn node(id: NodeId) -> Me {
        Me { cluster: 7, token: "secret".into(), id }
    }

    /// Node 1 on its own, and the listener that plays node 2.
    async fn one_and_two() -> (Peers, TcpListener) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let peer = listener.local_addr().unwrap().to_string();
        let nodes = vec![cluster::Member { id: 2, peer, http: String::new() }];
        let cluster = Cluster { id: 7, nodes, ledger: String::new() };
        (Peers::connect(&cluster, &node(1), Refused::default()), listener)
    }

    async fn call(listener: &TcpListener) -> TcpStream {
        let (mut stream, _) = listener.accept().await.unwrap();
        assert_eq!(wire::accept(&mut stream, &node(2)).await.unwrap(), 1);
        stream
    }

    async fn next(stream: &mut TcpStream) -> Msg {
        wire::read_frame(stream, wire::MAX_FRAME).await.unwrap().unwrap()
    }

    fn snapshot() -> Msg {
        let engine = Engine::default();
        Msg::InstallSnapshot { term: 1, snapshot: Box::new(Snapshot { last_index: 9, last_term: 1, engine }), round: 1 }
    }

    /// The other side takes nothing and does not hang up either, as behind a cut cable.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_connection_that_leads_nowhere_is_replaced_soon() {
        let (peers, listener) = one_and_two().await;
        let _silent = call(&listener).await;
        let begun = Instant::now();
        let busy = async {
            loop {
                let vote = Msg::Vote { term: 1, last_index: 1, last_term: 1 };
                for _ in 0..QUEUE {
                    peers.send(2, vote.clone());
                }
                sleep(Duration::from_millis(1)).await;
            }
        };
        tokio::select! {
            () = busy => {}
            _ = call(&listener) => {}
        }
        assert!(begun.elapsed() < Duration::from_secs(15), "{:?}", begun.elapsed());
    }

    #[tokio::test]
    async fn a_second_copy_of_a_snapshot_waits_for_the_first() {
        let (peers, listener) = one_and_two().await;
        let mut stream = call(&listener).await;
        let vote = |term| Msg::Vote { term, last_index: 1, last_term: 1 };
        // Whatever is sent before the connection is ready at both ends gets lost.
        let mut term = 1;
        peers.send(2, vote(term));
        while timeout(Duration::from_millis(20), stream.peek(&mut [0])).await.is_err() {
            term += 1;
            peers.send(2, vote(term));
        }
        while next(&mut stream).await != vote(term) {}

        for _ in 0..5 {
            peers.send(2, snapshot());
        }
        peers.send(2, vote(0));
        assert_eq!(next(&mut stream).await, snapshot());
        assert_eq!(next(&mut stream).await, vote(0));
        // It got there, so the next one may leave.
        peers.send(2, snapshot());
        assert_eq!(next(&mut stream).await, snapshot());
    }
}
