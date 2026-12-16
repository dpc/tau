use std::io::{Read, Write};

use super::*;

/// Blocking ordered duplex bytes. Clone for independent reader and writer
/// workers. Dropping the last handle aborts an unfinished stream.
#[derive(Clone)]
pub struct Stream(pub(super) Arc<Endpoint>);

impl Stream {
    /// Queue EOF after earlier bytes. Reads remain valid.
    pub fn shutdown_write(&self) -> io::Result<()> {
        self.0.wait(None, |s| {
            if s.finished {
                return Ok(Some(((), None)));
            }
            s.finished = true;
            if s.eof {
                self.0.client.0.sockets.changed.notify_all();
            }
            Ok(Some(((), Some(Op::Stream(Frame::Fin)))))
        })
    }
    /// Block until both directions finish or the stream is reset. This does
    /// not consume bytes or return credit. After read EOF a worker can use
    /// this to observe disconnects while another worker prepares a response.
    ///
    /// Shared streams also wait for the peer harness to acknowledge the
    /// final bytes and FIN. This does not imply application consumption.
    /// A lost acknowledgment leaves final inbound data and EOF readable.
    ///
    /// # Errors
    /// Returns the terminal socket error if either end aborts the stream.
    pub fn wait_closed(&self) -> io::Result<()> {
        self.0.wait(None, |s| {
            if s.unconfirmed {
                return Err(ErrorKind::ConnectionReset.into());
            }
            Ok((s.eof && s.finished && !s.awaiting_receipt).then_some(((), None)))
        })
    }
    /// Interrupt blocked workers and reset both directions.
    pub fn reset(&self) {
        self.0.close();
    }
}

impl Read for Stream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        self.0.wait(None, |s| {
            if s.bytes.is_empty() {
                return Ok(s.eof.then_some((0, None)));
            }
            let n = s.bytes.read(buf)?;
            Ok(Some((
                n,
                s.bytes.is_empty().then_some(Op::Stream(Frame::Consumed)),
            )))
        })
    }
}

impl Write for Stream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        self.0.wait(None, |s| {
            if s.finished {
                return Err(ErrorKind::BrokenPipe.into());
            }
            if !s.credit {
                return Ok(None);
            }
            s.credit = false;
            let n = buf.len().min(CHUNK);
            Ok(Some((n, Some(Op::Stream(Frame::Data(buf[..n].to_vec()))))))
        })
    }
    fn flush(&mut self) -> io::Result<()> {
        // Writes commit directly to the ordered transport FIFO. Waiting for
        // peer consumption here could deadlock two simultaneous flushes.
        self.0.wait(None, |_| Ok(Some(((), None))))
    }
}
