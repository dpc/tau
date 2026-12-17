//! Harness side of the private live protocol. Hold the controls for
//! the exact publishing/attaching generation; dropping one revokes it.
use std::io;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio::net::unix::{ReadHalf, WriteHalf};
use tokio::time::timeout;

use super::Client;
use crate::sharing::broker::*;
use crate::sharing::lease;

/// One publisher. Use one dedicated reader; a cancelled read retires it.
pub(crate) struct Listener(Client, UnixStream);
/// An unclaimed callback, not authority to dial yet.
pub(crate) struct Offer(Client, Id);
/// Publisher may now offer the stream for one backend connection. Drop to
/// reject.
pub(crate) struct Pending(UnixStream);
/// Hold and monitor the control independently of all opens.
pub(crate) struct Attached(UnixStream);
/// Cloneable opener, powerless once the attachment is dropped.
#[derive(Clone)]
pub(crate) struct Opener(Client, Id);
/// End-to-end duplex. Keep both halves through FINs and receipts. Cancellation
/// of either operation resets the entire stream: drop both halves.
pub(crate) struct Stream(UnixStream);

impl Client {
    async fn begin(&self, op: u8, id: Option<Id>) -> io::Result<UnixStream> {
        let owner = self.generation.ok_or_else(|| io::Error::other("offline"))?;
        let mut stream = UnixStream::connect(&self.socket).await?;
        lease::check_uid(&stream)?;
        stream.write_all(lease::VERSION).await?;
        stream.write_u8(op).await?;
        stream.write_all(&owner).await?;
        if let Some(id) = id {
            stream.write_all(&id).await?
        }
        Ok(stream)
    }

    /// Register a fresh bearer; no target or service name crosses IPC.
    pub(crate) async fn listen(self) -> io::Result<(Id, Listener)> {
        timeout(SETUP, async {
            let mut stream = self.begin(LISTEN, None).await?;
            let mut id = [0; 32];
            stream.read_exact(&mut id).await?;
            Ok((id, Listener(self, stream)))
        })
        .await?
    }

    /// Resolve one exact bearer, without opening any streams.
    pub(crate) async fn attach(self, token: Id) -> io::Result<(Attached, Opener)> {
        timeout(SETUP, async {
            let mut stream = self.begin(ATTACH, Some(token)).await?;
            let mut id = [0; 32];
            stream.read_exact(&mut id).await?;
            Ok((Attached(stream), Opener(self, id)))
        })
        .await?
    }
}

impl Listener {
    /// Await the next offer or fail on withdrawal.
    pub(crate) async fn next(&mut self) -> io::Result<Offer> {
        let mut id = [0; 32];
        self.1.read_exact(&mut id).await?;
        Ok(Offer(self.0.clone(), id))
    }
}

async fn success(mut stream: UnixStream) -> io::Result<UnixStream> {
    if stream.read_u8().await? != 0 {
        return Err(io::Error::other("rejected"));
    }
    Ok(stream)
}

impl Offer {
    /// Claim exactly once. Stale callbacks fail before publisher delivery.
    pub(crate) async fn claim(self) -> io::Result<Pending> {
        timeout(SETUP, async {
            let stream = self.0.begin(CLAIM, Some(self.1)).await?;
            success(stream).await.map(Pending)
        })
        .await?
    }
}

impl Pending {
    /// Complete the handshake after publisher acceptance.
    pub(crate) async fn accept(mut self) -> io::Result<Stream> {
        self.0.write_u8(0).await?;
        Ok(Stream(self.0))
    }

    /// Monitor in parallel with publisher acceptance.
    pub(crate) async fn cancelled(&mut self) {
        let _ = self.0.read_u8().await;
    }
}

impl Attached {
    /// Await revocation, lease loss or link failure.
    pub(crate) async fn closed(mut self) {
        let _ = self.0.read_u8().await;
    }
}

impl Opener {
    /// Make one effectful open attempt; never retry.
    pub(crate) async fn open(&self) -> io::Result<Stream> {
        timeout(SETUP, async {
            let stream = self.0.begin(OPEN, Some(self.1)).await?;
            success(stream).await.map(Stream)
        })
        .await?
    }
}

impl Stream {
    /// Separate pumps; empty frame means FIN, transport EOF means reset.
    pub(crate) fn split(&mut self) -> (Reader<'_>, Writer<'_>) {
        let (rx, tx) = self.0.split();
        (Reader(rx), Writer(tx))
    }
}

/// Bounded end-to-end frames.
pub(crate) struct Reader<'a>(ReadHalf<'a>);
/// Writes are backpressured by the transport.
pub(crate) struct Writer<'a>(WriteHalf<'a>);

const MAX: usize = 8192;
impl Reader<'_> {
    /// After FIN only the peer FIFO's final receipt may follow.
    pub(crate) async fn receipt(&mut self) -> io::Result<()> {
        if self.0.read_u16().await? != u16::MAX {
            return Err(io::Error::other("invalid drain receipt"));
        }
        Ok(())
    }

    /// Read once per credit, stopping on empty FIN.
    pub(crate) async fn read(&mut self) -> io::Result<Vec<u8>> {
        let size = self.0.read_u16().await? as usize;
        if MAX < size {
            return Err(io::Error::other("oversized frame"));
        }
        let mut frame = vec![0; size];
        self.0.read_exact(&mut frame).await?;
        Ok(frame)
    }
}
impl Writer<'_> {
    /// Acknowledge the opposite FIN after writing our own.
    pub(crate) async fn acknowledge(&mut self) -> io::Result<()> {
        self.0.write_u16(u16::MAX).await
    }

    /// Write up to 8192 bytes or an empty FIN.
    pub(crate) async fn write(&mut self, frame: &[u8]) -> io::Result<()> {
        if frame.len() > MAX {
            return Err(io::Error::other("oversized frame"));
        }
        self.0.write_u16(frame.len() as u16).await?;
        self.0.write_all(frame).await
    }
}
