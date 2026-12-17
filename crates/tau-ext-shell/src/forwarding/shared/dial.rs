//! Connect within one offer's budget; fall back only after a known failure.
use std::io;
use std::net::ToSocketAddrs;
use std::time::{Duration, Instant};

use rustix_v1::event::{PollFd, PollFlags, Timespec, poll};
use rustix_v1::io::Errno;
use socket2::{SockAddr, Socket, Type};

use super::target::Target;

/// Resolve and dial in a bounded socket worker, never in tool setup.
pub(super) fn dial(target: &Target, cancelled: impl Fn() -> bool) -> io::Result<Socket> {
    let budget = Budget {
        deadline: Instant::now() + Duration::from_secs(4),
        cancelled: &cancelled,
    };
    budget.check()?;
    match target {
        Target::Unix(addr) => budget.connect(addr)?,
        Target::Numeric(addr) => budget.connect(&(*addr).into())?,
        Target::Host(host, port) => {
            // The platform resolver can block beyond the deadline. Keep the
            // worker's slot until it returns, and discard late results.
            let addrs = (host.as_str(), *port).to_socket_addrs();
            budget.check()?;
            for addr in addrs? {
                if let Some(sock) = budget.connect(&addr.into())? {
                    return Ok(sock);
                }
            }
            None
        }
    }
    .ok_or_else(|| io::ErrorKind::NotConnected.into())
}

struct Budget<'a> {
    /// Shared by DNS and all candidate addresses.
    deadline: Instant,
    /// Whether the offer or publication was withdrawn.
    cancelled: &'a dyn Fn() -> bool,
}

impl Budget<'_> {
    fn check(&self) -> io::Result<Duration> {
        if (self.cancelled)() {
            return Err(io::ErrorKind::ConnectionAborted.into());
        }
        self.deadline
            .checked_duration_since(Instant::now())
            .filter(|remaining| !remaining.is_zero())
            .ok_or_else(|| io::ErrorKind::TimedOut.into())
    }

    /// `None` means the address failed definitively. Stop on cancellation,
    /// timeout, or any failure that could leave a connection established.
    fn connect(&self, addr: &SockAddr) -> io::Result<Option<Socket>> {
        self.check()?;
        let sock = match Socket::new(addr.domain(), Type::STREAM, None) {
            Ok(sock) => sock,
            // An IPv6 candidate need not be usable in this namespace.
            Err(e) if e.raw_os_error() == Some(libc::EAFNOSUPPORT) => return Ok(None),
            Err(e) => return Err(e),
        };
        sock.set_nonblocking(true)?;
        self.check()?;
        let error = match sock.connect(addr) {
            Ok(()) => None,
            Err(e) if e.raw_os_error() == Some(libc::EINPROGRESS) => {
                self.wait_for_connect(&sock)?
            }
            Err(e) => Some(e),
        };
        self.check()?;
        if let Some(e) = error {
            return failed(e);
        }
        sock.set_nonblocking(false)?;
        Ok(Some(sock))
    }

    fn wait_for_connect(&self, sock: &Socket) -> io::Result<Option<io::Error>> {
        let mut fds = [PollFd::new(sock, PollFlags::OUT)];
        loop {
            let tick = self.check()?.min(Duration::from_millis(100));
            let timeout = Timespec {
                tv_sec: 0,
                tv_nsec: tick.subsec_nanos().into(),
            };
            match poll(&mut fds, Some(&timeout)) {
                Err(Errno::INTR) | Ok(0) => continue,
                Err(e) => return Err(e.into()),
                Ok(_) => {
                    self.check()?;
                    return sock.take_error();
                }
            }
        }
    }
}

fn failed(error: io::Error) -> io::Result<Option<Socket>> {
    // In particular, Linux AF_UNIX EAGAIN means backlog full, not
    // asynchronous success. Never repeat an ambiguous connect.
    match error.kind() {
        io::ErrorKind::Interrupted | io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock => {
            Err(error)
        }
        _ => Ok(None),
    }
}
