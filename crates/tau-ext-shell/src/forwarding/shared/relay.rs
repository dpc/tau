//! One dial per accepted client. Both directions keep independent FINs.
use std::net::{Shutdown, SocketAddr};
use std::os::unix::net::UnixListener;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use std::{io, thread};

use rustix_v1::event::{PollFd, PollFlags, Timespec, poll};
use rustix_v1::io::Errno;
use socket2::{SockAddr, Socket, Type};
use tau_client::socket::{Attachment, CapabilityListener, Offer, Stream};

use super::Slot;

/// Keep the exact configured string as policy; no DNS or relative paths.
pub(super) fn address(target: &str) -> Option<SockAddr> {
    if target.starts_with('/') && !target.contains('\0') {
        return SockAddr::unix(target).ok();
    }
    let addr = target.parse::<SocketAddr>().ok()?;
    (addr.ip().is_loopback() && addr.port() != 0 && !target.contains('%')).then(|| addr.into())
}

const CHECK: Timespec = Timespec {
    tv_sec: 0,
    tv_nsec: 100_000_000,
};

/// Only this side knows the backend address.
pub(super) fn publish(
    listener: Arc<CapabilityListener>,
    target: String,
    targets: Vec<String>,
    streams: Arc<AtomicUsize>,
) {
    while let Ok(offer) = listener.offer() {
        let Some(slot) = Slot::acquire(&streams) else {
            continue;
        };
        if !targets.contains(&target) {
            break;
        }
        let Some(addr) = address(&target) else { break };
        let _ = thread::Builder::new()
            .name("socket-dial".into())
            .spawn(move || {
                if let Ok(local) = dial(&offer, &addr)
                    && let Ok(stream) = offer.accept()
                {
                    relay(local, stream, slot);
                }
            });
    }
}

fn dial(offer: &Offer, addr: &SockAddr) -> io::Result<Socket> {
    let sock = Socket::new(addr.domain(), Type::STREAM, None)?;
    sock.set_nonblocking(true)?;
    let deadline = Instant::now() + Duration::from_secs(4);
    if offer.is_cancelled() {
        return Err(io::ErrorKind::ConnectionAborted.into());
    }
    if let Err(e) = sock.connect(addr) {
        // In particular, Linux AF_UNIX EAGAIN means backlog full, not
        // asynchronous success. Never repeat an ambiguous connect.
        if e.raw_os_error() != Some(libc::EINPROGRESS) {
            return Err(e);
        }
        let mut fds = [PollFd::new(&sock, PollFlags::OUT)];
        loop {
            if offer.is_cancelled() || Instant::now() >= deadline {
                return Err(io::ErrorKind::TimedOut.into());
            }
            match poll(&mut fds, Some(&CHECK)) {
                Err(Errno::INTR) | Ok(0) => continue,
                Err(e) => return Err(e.into()),
                Ok(_) => break,
            }
        }
        if let Some(e) = sock.take_error()? {
            return Err(e);
        }
    }
    sock.set_nonblocking(false)?;
    Ok(sock)
}

/// Keep accepting while the control remains valid, including while earlier
/// opens are still in flight.
pub(super) fn forward(
    listener: UnixListener,
    attachment: Arc<Attachment>,
    streams: Arc<AtomicUsize>,
) {
    let mut fds = [PollFd::new(&listener, PollFlags::IN)];
    while !attachment.is_closed() {
        match poll(&mut fds, Some(&CHECK)) {
            Err(Errno::INTR) | Ok(0) => continue,
            Err(_) => break,
            Ok(_) => {}
        }
        let local = match listener.accept() {
            Ok((local, _)) => local,
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
                ) =>
            {
                continue;
            }
            Err(_) => break,
        };
        let Some(slot) = Slot::acquire(&streams) else {
            continue;
        };
        let route = attachment.clone();
        let _ = thread::Builder::new()
            .name("socket-open".into())
            .spawn(move || {
                if local.set_nonblocking(false).is_ok()
                    && let Ok(stream) = route.open()
                {
                    relay(local.into(), stream, slot);
                }
            });
    }
}

fn relay(local: Socket, mut remote: Stream, _slot: Slot) {
    // A stalled local write cannot observe remote revocation. Bound that
    // wait, leaving idle reads unrestricted and interruptible by shutdown.
    if local
        .set_write_timeout(Some(Duration::from_secs(5)))
        .is_err()
    {
        return;
    }
    let local_eof = AtomicBool::new(false);
    thread::scope(|scope| {
        let mut writer = remote.clone();
        let upload = &local;
        let finished = &local_eof;
        let worker = thread::Builder::new()
            .name("socket-up".into())
            .spawn_scoped(scope, move || {
                let upload_result = io::copy(&mut &*upload, &mut writer).and_then(|_| {
                    // Publish local EOF before a peer can respond to our FIN.
                    finished.store(true, Ordering::Release);
                    writer.shutdown_write()
                });
                if upload_result.is_err() {
                    writer.reset();
                    let _ = upload.shutdown(Shutdown::Both);
                }
            });
        if worker.is_err() || download(&local, &mut remote, &local_eof).is_err() {
            remote.reset();
            let _ = local.shutdown(Shutdown::Both);
        }
    });
}

fn download(mut local: &Socket, remote: &mut Stream, local_eof: &AtomicBool) -> io::Result<()> {
    io::copy(remote, &mut local)?;
    // If local FIN was first, fence peer delivery before giving the local
    // client its final EOF. Otherwise the application must see EOF before
    // it can finish its reply. Observe resets even after half-close.
    if local_eof.load(Ordering::Acquire) {
        remote.wait_closed()?;
        local.shutdown(Shutdown::Write)
    } else {
        local.shutdown(Shutdown::Write)?;
        remote.wait_closed()
    }
}
