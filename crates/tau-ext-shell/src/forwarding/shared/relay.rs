//! One backend connection per accepted client. Both directions keep independent
//! FINs.
use std::net::Shutdown;
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;
use std::{io, thread};

use rustix_v1::event::{PollFd, PollFlags, Timespec, poll};
use rustix_v1::io::Errno;
use socket2::Socket;
use tau_client::socket::{Attachment, CapabilityListener, Stream};

use super::Slot;
use super::dial::dial;
use super::target::Target;

const CHECK: Timespec = Timespec {
    tv_sec: 0,
    tv_nsec: 100_000_000,
};

/// Only this side knows the backend address.
pub(super) fn publish(
    listener: Arc<CapabilityListener>,
    target: Target,
    streams: Arc<AtomicUsize>,
) {
    let target = Arc::new(target);
    while let Ok(offer) = listener.offer() {
        let Some(slot) = Slot::acquire(&streams) else {
            continue;
        };
        let target = target.clone();
        let _ = thread::Builder::new()
            .name("socket-dial".into())
            .spawn(move || {
                // Keep the slot through DNS and connect, including on failure.
                if let Ok(local) = dial(&target, || offer.is_cancelled())
                    && let Ok(stream) = offer.accept()
                {
                    relay(local, stream, slot);
                }
            });
    }
}

/// Keep accepting while the control remains valid, including while earlier
/// opens are still in flight.
pub(super) fn forward(
    listener: UnixListener,
    stop: UnixStream,
    attachment: Arc<Attachment>,
    streams: Arc<AtomicUsize>,
) {
    accept_loop(
        listener,
        stop,
        || attachment.is_closed(),
        |local| {
            let Some(slot) = Slot::acquire(&streams) else {
                return;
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
        },
    );
}

pub(super) fn accept_loop(
    listener: UnixListener,
    stop: UnixStream,
    closed: impl Fn() -> bool,
    mut dispatch: impl FnMut(UnixStream),
) {
    // Local close wakes poll immediately. Remote revocation still needs CHECK.
    let mut fds = [
        PollFd::new(&listener, PollFlags::IN),
        PollFd::new(&stop, PollFlags::IN),
    ];
    while !closed() {
        match poll(&mut fds, Some(&CHECK)) {
            Err(Errno::INTR) | Ok(0) => continue,
            Err(_) => break,
            Ok(_) if !fds[1].revents().is_empty() || closed() => break,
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
        dispatch(local);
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
