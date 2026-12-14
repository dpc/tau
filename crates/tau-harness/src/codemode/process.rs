//! One supervisor owns and reaps one restricted child; no harness-loop I/O.

use std::io::{self, Read, Write};
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use serde::Deserialize;

/// Bounded output frame from one completed feed.
#[derive(Deserialize)]
pub(super) struct Outcome {
    /// Stdout emitted before returning or raising.
    pub(super) printed: String,
    /// Rendered expression or exception.
    pub(super) result: Result<String, String>,
}

/// A single REPL with a private, deadline-bounded framing socket.
pub(super) struct Process {
    /// Reaped on every exit, including malformed or partial frames.
    child: Child,
    /// Parent end of the child's stdin/stdout pair.
    stream: UnixStream,
}

impl Process {
    pub(super) fn start(path: &Path) -> io::Result<Self> {
        let (stream, remote) = UnixStream::pair()?;
        let deadline = Some(Duration::from_secs(5));
        stream.set_read_timeout(deadline)?;
        stream.set_write_timeout(deadline)?;
        let child = Command::new(path)
            .env_clear()
            .current_dir("/")
            .stdin(Stdio::from(OwnedFd::from(remote.try_clone()?)))
            .stdout(Stdio::from(OwnedFd::from(remote)))
            .stderr(Stdio::null())
            .spawn()?;
        Ok(Self { child, stream })
    }

    pub(super) fn running(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    pub(super) fn feed(
        &mut self,
        code: &str,
        mut exchange: impl FnMut(super::bridge::Request, &mut Child) -> io::Result<serde_json::Value>,
    ) -> io::Result<Outcome> {
        self.stream.write_all(&(code.len() as u32).to_be_bytes())?;
        self.stream.write_all(code.as_bytes())?;
        loop {
            let mut header = [0; 4];
            self.stream.read_exact(&mut header)?;
            let size = u32::from_be_bytes(header) as usize;
            // JSON string escaping can expand the worker's two 16 KiB strings.
            if size > 200 * 1024 {
                return Err(io::Error::other("oversized exec response"));
            }
            let mut bytes = vec![0; size];
            self.stream.read_exact(&mut bytes)?;
            #[derive(Deserialize)]
            #[serde(untagged)]
            enum Frame {
                Callback { host: super::bridge::Request },
                Done(Outcome),
            }
            match serde_json::from_slice(&bytes)? {
                Frame::Done(done) => return Ok(done),
                Frame::Callback { host } => {
                    let events = matches!(
                        host,
                        super::bridge::Request::Wait { .. } | super::bridge::Request::Select { .. }
                    );
                    let value = exchange(host, &mut self.child)?;
                    // Match the worker's host_bridge limits. Only event
                    // payloads need room for a MiB of text with sixfold JSON
                    // escaping.
                    let limit = if events && value.get("ok").is_some() {
                        6656 * 1024
                    } else {
                        200 * 1024
                    };
                    let reply = serde_json::to_vec(&value)?;
                    if reply.len() > limit {
                        return Err(io::Error::other("oversized exec callback reply"));
                    }
                    self.stream.write_all(&(reply.len() as u32).to_be_bytes())?;
                    self.stream.write_all(&reply)?;
                }
            }
        }
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
