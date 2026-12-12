//! Worker-only upstream store. Each live handle keeps its own socket so
//! revoking one caller also releases exactly its transfers at the next hop.
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::Instant;

use socket2::{Domain, SockAddr, Socket, Type};
use tau_client::blob_socket::{Stream, Transfer};
use tau_client::{BlobDownload, BlobUpload};
use tau_proto::{BlobDescriptor, BlobError, BlobOp, BlobSize, BlobValue};

use super::{TRANSFER_LIFETIME, TRANSFER_LIMIT};

/// Immutable projection path and bounded set of active transfers.
pub(super) struct Forwarded {
    /// Captured by the harness constructor, never read from a request.
    path: PathBuf,
    /// At most TRANSFER_LIMIT entries; IDs are typed and private.
    live: Vec<Live>,
}

struct Live {
    /// Configured session owner.
    owner: String,
    /// Revocable downstream connection generation.
    connection: String,
    /// Exact granted handle.
    transfer: Transfer,
    /// Fixed lifetime, independent of chunk activity.
    expires: Instant,
    /// Closing this stream revokes upstream ownership.
    socket: UnixStream,
}

impl Forwarded {
    /// Records a projection without doing I/O on the harness loop.
    pub(super) fn new(path: PathBuf) -> Self {
        Self { path, live: vec![] }
    }

    /// Releases every transfer for one departed connection.
    pub(super) fn disconnect(&mut self, connection: &str) {
        self.live.retain(|live| live.connection != connection);
    }

    /// Drops absolute-deadline transfers even when the store is idle.
    pub(super) fn expire(&mut self, now: Instant) {
        self.live.retain(|live| live.expires > now);
    }

    fn connect(&self) -> Result<UnixStream, BlobError> {
        // A full local listen queue must not stall the sole worker.
        let connect = || -> std::io::Result<UnixStream> {
            let socket = Socket::new(Domain::UNIX, Type::STREAM, None)?;
            socket.set_nonblocking(true)?;
            socket.connect(&SockAddr::unix(&self.path)?)?;
            socket.set_nonblocking(false)?;
            Ok(socket.into())
        };
        connect().map_err(|_| BlobError::Unavailable)
    }

    /// Routes one authorized request. Transport loss is terminal, including
    /// an unknown Finalize outcome. Busy and invalid offsets remain retryable.
    pub(super) fn execute(
        &mut self,
        owner: &str,
        connection: &str,
        op: BlobOp,
        limit: u64,
    ) -> Result<BlobValue, BlobError> {
        if let Some(transfer) = Transfer::required(&op) {
            let index = self
                .live
                .iter()
                .position(|live| live.transfer == transfer)
                .ok_or(BlobError::Unavailable)?;
            let live = &self.live[index];
            if live.connection != connection || live.owner != owner {
                return Err(BlobError::Permission);
            }
            let reply = Stream::new(&live.socket).call(&op);
            if !matches!(
                reply,
                Ok(Ok(BlobValue::Written { .. })
                    | Ok(BlobValue::Chunk { .. })
                    | Err(BlobError::Busy | BlobError::Invalid))
            ) {
                self.live.swap_remove(index);
            }
            return reply.map_err(|_| BlobError::Unavailable)?;
        }
        match &op {
            BlobOp::List { .. } => return Err(BlobError::Permission),
            BlobOp::Begin { size, .. } if size.get() > limit => return Err(BlobError::Invalid),
            BlobOp::Begin { .. } | BlobOp::Open { .. } if self.live.len() >= TRANSFER_LIMIT => {
                return Err(BlobError::Busy);
            }
            _ => {}
        }
        let expires = Instant::now() + TRANSFER_LIFETIME;
        let socket = self.connect()?;
        let value = call(&socket, &op)?;
        if let BlobValue::Opened { descriptor, .. } = &value
            && descriptor.size.get() > limit
        {
            return Err(BlobError::Invalid);
        }
        if let Some(transfer) = Transfer::granted(&value) {
            self.live.push(Live {
                owner: owner.to_owned(),
                connection: connection.to_owned(),
                transfer,
                expires,
                socket,
            });
        }
        Ok(value)
    }

    /// Uploads internal trace and recall originals with full identity checks.
    pub(super) fn put_original(
        &self,
        name: &str,
        mime: &str,
        bytes: &[u8],
        limit: u64,
        cancelled: &impl Fn() -> bool,
    ) -> Result<BlobDescriptor, BlobError> {
        if bytes.len() as u64 > limit {
            return Err(BlobError::Invalid);
        }
        if cancelled() {
            return Err(BlobError::Unavailable);
        }
        let socket = self.connect()?;
        let mut upload = BlobUpload::with_metadata(
            bytes.to_vec(),
            Some(name.to_owned()),
            Some(mime.to_owned()),
        )?;
        while let Some(op) = upload.next_op() {
            if cancelled() {
                return Err(BlobError::Unavailable);
            }
            upload.accept(call(&socket, &op)?)?;
        }
        upload.descriptor().cloned().ok_or(BlobError::Integrity)
    }

    /// Verifies the exact prepared descriptor as well as the payload.
    pub(super) fn image(
        &self,
        descriptor: &BlobDescriptor,
        limit: u64,
        alive: &impl Fn() -> bool,
    ) -> Result<Vec<u8>, BlobError> {
        let socket = self.connect()?;
        let mut download =
            BlobDownload::with_max_bytes(descriptor.key.clone(), BlobSize::new(limit)?);
        while let Some(op) = download.next_op() {
            if !alive() {
                return Err(BlobError::Unavailable);
            }
            download.accept(call(&socket, &op)?)?;
            if download.descriptor() != Some(descriptor) {
                return Err(BlobError::Integrity);
            }
        }
        download.into_bytes()
    }
}

fn call(socket: &UnixStream, op: &BlobOp) -> Result<BlobValue, BlobError> {
    Stream::new(socket)
        .call(op)
        .map_err(|_| BlobError::Unavailable)?
}
