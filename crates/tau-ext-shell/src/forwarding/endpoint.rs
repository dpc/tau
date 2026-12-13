//! A local listener, bound once for one attachment generation.
use std::net::Shutdown;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock, Weak};
use std::time::Duration;
use std::{io, thread};

use rustix_v1::event::{PollFd, PollFlags, poll};
use rustix_v1::io::Errno;
use tau_client::socket::{Attachment, Stream};

use super::OwnedPath;

/// Stops local admission and all relays when its registration retires.
pub(super) struct Endpoint {
    /// Local discovery path for this registration only.
    _path: OwnedPath,
    /// Interrupt accept and retire all live copies on withdrawal.
    stop: UnixStream,
    /// Joins only local admission, never broker setup or copy I/O.
    worker: Option<thread::JoinHandle<()>>,
}

impl Endpoint {
    pub(super) fn bind(
        path: &Path,
        attachment: Attachment,
        connections: Arc<AtomicUsize>,
    ) -> io::Result<Self> {
        Self::listen(path, "provider-listener", move |listener, stopped| {
            accept(listener, Arc::new(attachment), stopped, connections);
        })
    }

    /// Owns the bound path and interrupts admission on withdrawal.
    pub(super) fn listen(
        path: &Path,
        name: &str,
        run: impl FnOnce(UnixListener, &UnixStream) + Send + 'static,
    ) -> io::Result<Self> {
        let (stop, stopped) = UnixStream::pair()?;
        let listener = UnixListener::bind(path)?;
        let path = OwnedPath::new(path)?;
        let worker = listener.set_nonblocking(true).and_then(|()| {
            thread::Builder::new()
                .name(name.into())
                .spawn(move || run(listener, &stopped))
        })?;
        Ok(Self {
            _path: path,
            stop,
            worker: Some(worker),
        })
    }
}

impl Drop for Endpoint {
    fn drop(&mut self) {
        let _ = self.stop.shutdown(Shutdown::Both);
        let worker = self.worker.take().expect("listener worker");
        let _ = worker.join();
    }
}

fn accept(
    listener: UnixListener,
    attachment: Arc<Attachment>,
    stopped: &UnixStream,
    connections: Arc<AtomicUsize>,
) {
    let live = admit(listener, stopped, 40, |local| {
        // The client has 128 slots. Leave at least two per configured export
        // for control, including watches whose publisher has yet to appear.
        connections
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
                (n < 96).then_some(n + 1)
            })
            .ok()?;
        let connection = Arc::new(Connection {
            connections: connections.clone(),
            local,
            remote: OnceLock::new(),
        });
        let live = Arc::downgrade(&connection);
        let route = attachment.clone();
        let _ = thread::Builder::new()
            .name("provider-down".into())
            .spawn(move || connection.run(&route));
        Some(live)
    });
    attachment.close();
    for connection in live {
        connection.abort();
    }
}

/// Returns the remaining workers to interrupt after admission closes.
pub(super) fn admit<T>(
    listener: UnixListener,
    stopped: &UnixStream,
    limit: usize,
    mut spawn: impl FnMut(UnixStream) -> Option<Weak<T>>,
) -> impl Iterator<Item = Arc<T>> {
    let mut live: Vec<Weak<T>> = vec![];
    let mut fds = [
        PollFd::new(stopped, PollFlags::IN),
        PollFd::new(&listener, PollFlags::IN),
    ];
    loop {
        match poll(&mut fds, None) {
            Err(Errno::INTR) => continue,
            Ok(_) if fds[0].revents().is_empty() => {}
            _ => break,
        }
        let Ok((local, _)) = listener.accept() else {
            thread::sleep(Duration::from_millis(10));
            continue;
        };
        live.retain(|w| w.strong_count() > 0);
        if live.len() >= limit || local.set_nonblocking(false).is_err() {
            continue;
        }
        live.extend(spawn(local));
    }
    live.into_iter().filter_map(|w| w.upgrade())
}

/// A blocked write on either side must be interruptible on withdrawal.
struct Connection {
    /// Includes pending opens until the last relay worker exits.
    connections: Arc<AtomicUsize>,
    /// Client in this shell environment.
    local: UnixStream,
    /// Filled once setup completes.
    remote: OnceLock<Stream>,
}

impl Drop for Connection {
    fn drop(&mut self) {
        self.connections.fetch_sub(1, Ordering::Relaxed);
    }
}

impl Connection {
    fn abort(&self) {
        // Invalidate the stream before local shutdown wakes the upload
        // worker. A forced EOF must not race a clean FIN onto the wire.
        if let Some(remote) = self.remote.get() {
            remote.reset();
        }
        let _ = self.local.shutdown(Shutdown::Both);
    }

    // On Linux a full close wakes POLLHUP, even after a prior write
    // half-close. Completing the response or aborting also shuts down our
    // write half and wakes this wait. On other Unix platforms we rely on
    // response writes, publisher timeouts or withdrawal to detect loss.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn wait_for_close(&self) {
        let mut fds = [PollFd::new(&self.local, PollFlags::empty())];
        while matches!(poll(&mut fds, None), Err(Errno::INTR)) {}
        self.abort();
    }

    fn run(self: Arc<Self>, route: &Attachment) {
        let Ok(mut remote) = route.open() else {
            return;
        };
        assert!(
            self.remote.set(remote.clone()).is_ok(),
            "one open per local socket"
        );
        let upload = self.clone();
        let mut writer = remote.clone();
        let worker = thread::Builder::new()
            .name("provider-up".into())
            .spawn(move || {
                if io::copy(&mut &upload.local, &mut writer).is_err()
                    || writer.shutdown_write().is_err()
                {
                    upload.abort();
                    return;
                }
                #[cfg(any(target_os = "linux", target_os = "android"))]
                upload.wait_for_close();
            });
        if worker.is_err()
            || io::copy(&mut remote, &mut &self.local).is_err()
            || self.local.shutdown(Shutdown::Write).is_err()
            || remote.wait_closed().is_err()
        {
            self.abort();
        }
    }
}
