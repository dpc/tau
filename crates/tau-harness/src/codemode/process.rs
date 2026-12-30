//! One supervisor owns and reaps one restricted child; no harness-loop I/O.

use std::io::{self, Read, Write};
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use serde::Deserialize;

/// Host-validated worker answer. Staging cannot accept raw diagnostic text.
#[derive(Clone, Deserialize)]
#[serde(try_from = "String")]
pub(crate) struct FinishText(std::sync::Arc<str>);

impl TryFrom<String> for FinishText {
    type Error = &'static str;
    fn try_from(text: String) -> Result<Self, Self::Error> {
        if text.len() > tau_proto::EXEC_FINAL_MAX_BYTES || text.trim().is_empty() {
            return Err("invalid exec answer");
        }
        Ok(Self(text.into()))
    }
}

impl FinishText {
    /// Borrow the exact checked answer, without trailer parsing or trimming.
    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}

/// Bounded output frame from one completed feed.
#[derive(Deserialize)]
pub(super) struct Outcome {
    /// At least one Scheme read tried to consume a handle.
    #[serde(default)]
    pub(super) implicit_wait: bool,
    /// Stdout emitted before returning or raising.
    pub(super) printed: String,
    /// Rendered expression or exception.
    pub(super) result: Result<String, String>,
    /// Validated candidate only; the harness decides whether to publish it.
    pub(super) finish: Option<FinishText>,
    /// Nonterminal assistant output for the user transcript only.
    pub(super) print_user: Option<FinishText>,
}

/// A single REPL with a private, deadline-bounded framing socket.
pub(super) struct Process {
    /// Reaped on every exit, including malformed or partial frames.
    child: Child,
    /// Parent end of the child's stdin/stdout pair.
    stream: UnixStream,
}

impl Process {
    pub(super) fn start(worker: &super::Worker) -> io::Result<Self> {
        let (stream, remote) = UnixStream::pair()?;
        let deadline = Some(Duration::from_secs(5));
        stream.set_read_timeout(deadline)?;
        stream.set_write_timeout(deadline)?;
        let child = Command::new(&worker.executable)
            .arg(worker.argument)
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
        let mut image_requested = false;
        loop {
            let mut header = [0; 4];
            self.stream.read_exact(&mut header)?;
            let size = u32::from_be_bytes(header) as usize;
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
            let mut input = bytes.as_slice();
            let frame = ciborium::de::from_reader_with_recursion_limit(&mut input, 128)
                .map_err(io::Error::other)?;
            if !input.is_empty() {
                return Err(io::Error::other("trailing exec response"));
            }
            match frame {
                Frame::Done(done) => {
                    if (done.finish.is_some() && done.print_user.is_some())
                        || ((done.finish.is_some() || done.print_user.is_some())
                            && (done.result.is_err() || image_requested))
                    {
                        return Err(io::Error::other("invalid exec delivery response"));
                    }
                    return Ok(done);
                }
                Frame::Callback { host } => {
                    image_requested |= matches!(
                        host,
                        super::bridge::Request::PrintImage { .. }
                            | super::bridge::Request::PrintAudio { .. }
                    );
                    let resolve = matches!(host, super::bridge::Request::Resolve { .. });
                    let events = resolve
                        || matches!(
                            host,
                            super::bridge::Request::Wait { .. }
                                | super::bridge::Request::Peek { .. }
                                | super::bridge::Request::Select { .. }
                                | super::bridge::Request::Recall { .. }
                        );
                    let mut value = exchange(host, &mut self.child)?;
                    // Correlate the result before the worker must decide
                    // whether it has room for even the encoded payload.
                    if resolve && let Some(ok) = value.get_mut("ok") {
                        let fields = ok
                            .as_array_mut()
                            .filter(|v| v.len() == 3)
                            .ok_or_else(|| io::Error::other("invalid resolution"))?;
                        let event = fields.pop().expect("resolution body");
                        let header =
                            tau_proto::encode_message_to_vec(&value).map_err(io::Error::other)?;
                        self.stream
                            .write_all(&(header.len() as u32).to_be_bytes())?;
                        self.stream.write_all(&header)?;
                        value = serde_json::json!({"ok":event});
                    }
                    // Match the worker's separate event and control bounds.
                    let limit = if events && value.get("ok").is_some() {
                        6656 * 1024
                    } else {
                        200 * 1024
                    };
                    let reply =
                        tau_proto::encode_message_to_vec(&value).map_err(io::Error::other)?;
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
