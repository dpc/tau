// Socket adapter is exercised by broker integration tests until the extension
// edge lands.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) mod sockets;
use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio::time::{Instant, sleep, timeout_at};

use super::{Lease, lease};

/// A single attempt tied to the lease monitor.
#[derive(Clone)]
pub(crate) struct Client {
    /// No independent executor lifetime.
    pub(crate) runtime: tokio::runtime::Handle,
    /// Fixed socket; never keeps a lease alive.
    socket: PathBuf,
    /// Captured when the harness admits the job.
    generation: Option<[u8; 32]>,
    /// Nonrenewable even while queued.
    deadline: Instant,
}

impl Lease {
    /// Capture exactly one generation for an admitted request.
    pub(crate) fn client(&self) -> Client {
        Client {
            runtime: self.runtime.clone(),
            socket: self.socket.clone(),
            generation: *self.generation.borrow(),
            deadline: Instant::now() + super::TRANSFER,
        }
    }
}

impl Client {
    /// True means retry locally once; false means complete negative.
    pub(crate) async fn fetch(
        self,
        key: &tau_proto::BlobKey,
        alive: &AtomicBool,
    ) -> Result<bool, tau_proto::BlobError> {
        let call = async {
            let id = self.generation.ok_or_else(|| io::Error::other("offline"))?;
            let mut stream = UnixStream::connect(self.socket).await?;
            lease::check_uid(&stream)?;
            stream.write_all(lease::VERSION).await?;
            stream.write_u8(1).await?;
            stream.write_all(&id).await?;
            stream.write_all(key.as_str().as_bytes()).await?;
            stream.read_u8().await
        };
        let cancelled = async {
            while alive.load(Ordering::Acquire) {
                sleep(Duration::from_millis(25)).await;
            }
        };
        tokio::select! {
            biased;
            _=cancelled=>Err(tau_proto::BlobError::Unavailable),
            result=timeout_at(self.deadline,call)=>match result{
                Ok(Ok(0))=>Ok(true),
                Ok(Ok(1))=>Ok(false),
                _=>Err(tau_proto::BlobError::Unavailable),
            }
        }
    }
}

#[cfg(test)]
pub(super) fn fixture(socket: PathBuf) -> Client {
    Client {
        runtime: tokio::runtime::Handle::current(),
        socket,
        generation: Some([1; 32]),
        deadline: Instant::now() + super::TRANSFER,
    }
}
