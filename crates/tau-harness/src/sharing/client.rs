pub(crate) mod sockets;
use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio::runtime::Handle;
use tokio::time::{Instant, sleep, timeout_at};

use super::fetch_error::FetchError;
use super::{Lease, lease};

/// A single attempt tied to the lease monitor.
#[derive(Clone)]
pub(crate) struct Client {
    /// No independent executor lifetime.
    pub(crate) runtime: Handle,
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
        self.fetch_detailed(key, alive)
            .await
            .map_err(|error| match error {
                RequestError::Worker(FetchError::ReceiveBusy) => tau_proto::BlobError::Busy,
                _ => tau_proto::BlobError::Unavailable,
            })
    }

    pub(super) async fn fetch_detailed(
        self,
        key: &tau_proto::BlobKey,
        alive: &AtomicBool,
    ) -> Result<bool, RequestError> {
        let call = async {
            let id = self.generation.ok_or(RequestError::Offline)?;
            let mut stream = UnixStream::connect(self.socket)
                .await
                .map_err(|error| RequestError::Connect(error.kind()))?;
            lease::check_uid(&stream).map_err(|_| RequestError::WorkerIdentity)?;

            async {
                stream.write_all(lease::VERSION).await?;
                stream.write_u8(1).await?;
                stream.write_all(&id).await?;
                stream.write_all(key.as_str().as_bytes()).await
            }
            .await
            .map_err(|error| RequestError::Send(error.kind()))?;

            stream
                .read_u8()
                .await
                .map_err(|error| RequestError::Reply(error.kind()))
        };
        let cancelled = async {
            while alive.load(Ordering::Acquire) {
                sleep(Duration::from_millis(25)).await;
            }
        };
        // The worker sends only a terminal reply. A deadline without one
        // establishes a fetch timeout, not which stage the worker reached.
        let status = tokio::select! {
            biased;
            _ = cancelled => return Err(RequestError::Cancelled),
            result = timeout_at(self.deadline, call) => result.map_err(|_| RequestError::Deadline)??,
        };
        match status {
            0 => Ok(true),
            1 => Ok(false),
            status => Err(RequestError::Worker(FetchError::from_status(status))),
        }
    }
}

#[derive(Debug)]
pub(super) enum RequestError {
    Offline,
    Connect(io::ErrorKind),
    WorkerIdentity,
    Send(io::ErrorKind),
    Reply(io::ErrorKind),
    Deadline,
    Cancelled,
    Worker(FetchError),
}

impl std::fmt::Display for RequestError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Offline => f.write_str("sharing worker lease is offline"),
            Self::Connect(kind) => {
                write!(f, "could not connect to the local sharing worker: {kind}")
            }
            Self::WorkerIdentity => f.write_str("could not verify the local sharing worker's user"),
            Self::Send(kind) => write!(
                f,
                "could not send the request to the local sharing worker: {kind}"
            ),
            Self::Reply(io::ErrorKind::UnexpectedEof) => {
                f.write_str("local sharing worker closed the connection before replying")
            }
            Self::Reply(kind) => write!(f, "could not read the local sharing worker reply: {kind}"),
            Self::Deadline => {
                f.write_str("timed out waiting for the sharing worker to fetch the blob")
            }
            Self::Cancelled => f.write_str("sharing fetch was cancelled"),
            Self::Worker(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for RequestError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Worker(error) => Some(error),
            _ => None,
        }
    }
}

#[cfg(test)]
pub(super) fn fixture(socket: PathBuf) -> Client {
    Client {
        runtime: Handle::current(),
        socket,
        generation: Some([1; 32]),
        deadline: Instant::now() + super::TRANSFER,
    }
}
