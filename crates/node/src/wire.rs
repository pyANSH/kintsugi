//! Peers talk over TCP in frames: length, CRC-32C, postcard. The first frame each way is a [`Hello`], so a node
//! never takes a message from another cluster, another protocol, or a peer that dialled the wrong address.
use crate::crc::crc32c;
use kintsugi_core::raft::NodeId;
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::io::{Error, ErrorKind, Result};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::time::timeout;

/// To be raised when a message or an engine type in it changes, and also when `Engine::apply` does something else than
/// before: replicas that do not think alike must not share a log.
pub const VERSION: u16 = 3;
/// All that the header can say. A snapshot of the whole engine has to fit, and nothing limits that but memory.
pub const MAX_FRAME: usize = u32::MAX as usize;
/// A stranger may not make us buffer more than this.
const MAX_HELLO: usize = 64;
const HELLO_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hello {
    pub version: u16,
    pub cluster: u64,
    pub from: NodeId,
    pub to: NodeId,
}

fn invalid(why: impl Into<String>) -> Error {
    Error::new(ErrorKind::InvalidData, why.into())
}

/// Writes one frame and flushes it. If the future is dropped half way the stream is unusable.
pub async fn write_frame<W: AsyncWrite + Unpin>(w: &mut W, value: &impl Serialize) -> Result<()> {
    w.write_all(&encode(value)?).await?;
    w.flush().await
}

/// One frame, header included.
pub fn encode(value: &impl Serialize) -> Result<Vec<u8>> {
    let mut frame = postcard::to_extend(value, vec![0; 8]).map_err(|e| invalid(e.to_string()))?;
    let len = frame.len() - 8;
    if len > MAX_FRAME {
        return Err(invalid(format!("frame of {len} bytes is over the limit")));
    }
    let crc = crc32c(0, &frame[8..]);
    frame[..4].copy_from_slice(&(len as u32).to_le_bytes());
    frame[4..8].copy_from_slice(&crc.to_le_bytes());
    Ok(frame)
}

/// Reads one frame of at most `limit` bytes; `None` when the peer closed the stream between frames. If the
/// future is dropped half way the stream is unusable, so give it a task of its own instead of a `select!` arm.
pub async fn read_frame<T: DeserializeOwned, R: AsyncRead + Unpin>(r: &mut R, limit: usize) -> Result<Option<T>> {
    let mut header = [0; 8];
    if r.read(&mut header[..1]).await? == 0 {
        return Ok(None);
    }
    r.read_exact(&mut header[1..]).await?;
    let [len, crc] = [&header[..4], &header[4..]].map(|b| u32::from_le_bytes(b.try_into().unwrap()));
    if len as usize > limit {
        return Err(invalid(format!("frame of {len} bytes is over the limit of {limit}")));
    }
    // Grows with what really arrives, not with what the header claims.
    let mut body = Vec::new();
    if r.take(len as u64).read_to_end(&mut body).await? != len as usize {
        return Err(ErrorKind::UnexpectedEof.into());
    }
    if crc32c(0, &body) != crc {
        return Err(invalid("frame checksum mismatch"));
    }
    match postcard::take_from_bytes(&body) {
        Ok((value, [])) => Ok(Some(value)),
        Ok(_) => Err(invalid("frame has trailing bytes")),
        Err(e) => Err(invalid(e.to_string())),
    }
}

/// The dialling side: introduces this node as `from` and checks that `to` of the same cluster answers.
pub async fn dial<S: AsyncRead + AsyncWrite + Unpin>(s: &mut S, cluster: u64, from: NodeId, to: NodeId) -> Result<()> {
    timeout(HELLO_TIMEOUT, async {
        write_frame(s, &Hello { version: VERSION, cluster, from, to }).await?;
        check(read_hello(s).await?, cluster, to, from)
    })
    .await?
}

/// The accepting side: returns who is calling. A caller that fails the check gets no answer.
pub async fn accept<S: AsyncRead + AsyncWrite + Unpin>(s: &mut S, cluster: u64, me: NodeId) -> Result<NodeId> {
    timeout(HELLO_TIMEOUT, async {
        let hello = read_hello(s).await?;
        check(hello, cluster, hello.from, me)?;
        write_frame(s, &Hello { version: VERSION, cluster, from: me, to: hello.from }).await?;
        Ok(hello.from)
    })
    .await?
}

async fn read_hello<S: AsyncRead + Unpin>(s: &mut S) -> Result<Hello> {
    read_frame(s, MAX_HELLO).await?.ok_or_else(|| ErrorKind::UnexpectedEof.into())
}

fn check(got: Hello, cluster: u64, from: NodeId, to: NodeId) -> Result<()> {
    let want = Hello { version: VERSION, cluster, from, to };
    if got != want || from == to {
        return Err(invalid(format!("wrong peer: got {got:?}, want {want:?}")));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::duplex;

    async fn read_all(bytes: &[u8]) -> Result<Option<String>> {
        read_frame(&mut &bytes[..], 100).await
    }

    #[tokio::test]
    async fn frames_survive_the_trip_and_damage_is_noticed() {
        let mut bytes = Vec::new();
        write_frame(&mut bytes, &"porcelain").await.unwrap();
        assert_eq!(read_all(&bytes).await.unwrap().as_deref(), Some("porcelain"));
        assert_eq!(read_all(&[]).await.unwrap(), None);
        for cut in 1..bytes.len() {
            assert_eq!(read_all(&bytes[..cut]).await.unwrap_err().kind(), ErrorKind::UnexpectedEof);
        }
        for bit in 0..bytes.len() * 8 {
            let mut bad = bytes.clone();
            bad[bit / 8] ^= 1 << (bit % 8);
            assert!(read_all(&bad).await.is_err(), "bit {bit}");
        }
    }

    #[tokio::test]
    async fn a_frame_over_the_limit_is_refused_before_it_is_read() {
        let mut bytes = Vec::new();
        write_frame(&mut bytes, &"x".repeat(200)).await.unwrap();
        assert_eq!(read_all(&bytes[..8]).await.unwrap_err().kind(), ErrorKind::InvalidData);
    }

    /// The state of a cluster grows with what its runs say, and a node that missed a lot needs all of it at once.
    #[tokio::test]
    async fn a_snapshot_of_hundreds_of_megabytes_gets_through() {
        let state = "x".repeat(260 << 20);
        let mut bytes = Vec::new();
        write_frame(&mut bytes, &state).await.unwrap();
        assert!(read_frame::<String, _>(&mut &bytes[..], MAX_FRAME).await.unwrap().unwrap() == state);
    }

    #[tokio::test]
    async fn hello_admits_the_right_peer_only() {
        async fn meet(dialled: (u64, NodeId, NodeId), accepting: (u64, NodeId)) -> (Result<()>, Result<NodeId>) {
            let (mut a, mut b) = duplex(256);
            tokio::join!(
                async move { dial(&mut a, dialled.0, dialled.1, dialled.2).await },
                async move { accept(&mut b, accepting.0, accepting.1).await }
            )
        }
        let (dialled, accepted) = meet((7, 1, 2), (7, 2)).await;
        dialled.unwrap();
        assert_eq!(accepted.unwrap(), 1);
        for (dialler, acceptor) in [((8, 1, 2), (7, 2)), ((7, 1, 3), (7, 2)), ((7, 2, 2), (7, 2))] {
            let (dialled, accepted) = meet(dialler, acceptor).await;
            assert!(dialled.is_err() && accepted.is_err());
        }
        // Something that is not a peer at all.
        let (mut a, mut b) = duplex(256);
        a.write_all(b"GET / HTTP/1.1\r\n\r\n").await.unwrap();
        assert!(accept(&mut b, 7, 2).await.is_err());
    }
}
