//! Versioned, length-delimited CBOR with an absolute per-frame deadline.
use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

use tau_proto::{BLOB_FRAME_BYTES, BlobError, BlobOp, BlobValue};

const MAGIC: &[u8; 4] = b"TBL1";
const TIMEOUT: Duration = Duration::from_secs(15);

/// Blocking worker-side transport. Discard on any framing or I/O error.
pub struct Stream<'a>(&'a UnixStream);

impl<'a> Stream<'a> {
    /// Borrows a blocking stream for sequential operations only.
    pub fn new(socket: &'a UnixStream) -> Self {
        Self(socket)
    }

    /// Executes once; transport failures never trigger a retry.
    pub fn call(&self, op: &BlobOp) -> io::Result<Result<BlobValue, BlobError>> {
        self.send(op)?;
        let reply = self.receive()?;
        if let Ok(BlobValue::Chunk { bytes, .. }) = &reply
            && bytes.len() > tau_proto::BLOB_CHUNK_BYTES
        {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(reply)
    }

    /// Receives a request for validation and dispatch by `BlobClient`.
    pub fn request(&self) -> io::Result<BlobOp> {
        self.receive()
    }

    /// Returns one directed, typed outcome.
    pub fn reply(&self, result: &Result<BlobValue, BlobError>) -> io::Result<()> {
        self.send(result)
    }

    fn send(&self, value: &impl serde::Serialize) -> io::Result<()> {
        let mut frame = Vec::from(*MAGIC);
        frame.extend([0; 4]);
        ciborium::into_writer(value, &mut frame).map_err(|_| io::ErrorKind::InvalidData)?;
        if frame.len() > BLOB_FRAME_BYTES {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let len = (frame.len() - 8) as u32;
        frame[4..8].copy_from_slice(&len.to_be_bytes());
        let deadline = Instant::now() + TIMEOUT;
        let mut rest = frame.as_slice();
        while !rest.is_empty() {
            self.0.set_write_timeout(Some(remaining(deadline)?))?;
            let count = (&*self.0).write(rest)?;
            if count == 0 {
                return Err(io::ErrorKind::WriteZero.into());
            }
            rest = &rest[count..];
        }
        Ok(())
    }

    fn receive<T: serde::de::DeserializeOwned>(&self) -> io::Result<T> {
        let deadline = Instant::now() + TIMEOUT;
        let read = |mut dest: &mut [u8]| -> io::Result<()> {
            while !dest.is_empty() {
                self.0.set_read_timeout(Some(remaining(deadline)?))?;
                let count = (&*self.0).read(dest)?;
                if count == 0 {
                    return Err(io::ErrorKind::UnexpectedEof.into());
                }
                dest = &mut dest[count..];
            }
            Ok(())
        };
        let mut magic = [0; 4];
        read(&mut magic)?;
        let mut size = [0; 4];
        read(&mut size)?;
        let size = u32::from_be_bytes(size) as usize;
        if &magic != MAGIC || size > BLOB_FRAME_BYTES - 8 {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let mut body = vec![0; size];
        read(&mut body)?;
        let mut bytes = body.as_slice();
        let value = ciborium::from_reader(&mut bytes).map_err(|_| io::ErrorKind::InvalidData)?;
        if !bytes.is_empty() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(value)
    }
}

fn remaining(deadline: Instant) -> io::Result<Duration> {
    deadline
        .checked_duration_since(Instant::now())
        .ok_or_else(|| io::ErrorKind::TimedOut.into())
}
