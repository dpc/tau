//! Unix foreground ownership shared by the model and UI shell coordinators.

use std::io;
use std::mem::MaybeUninit;
use std::process::{Child, ExitStatus};
use std::sync::mpsc;
use std::thread::{self, JoinHandle};

/// What woke the coordinator. The observer's result comes through its join.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ShellWaitEvent {
    Observed,
    Cancelled,
    TimedOut,
}

impl ShellWaitEvent {
    /// Drain both wake sources, including a fallback channel receive.
    pub(super) fn collect(
        events: &mpsc::Receiver<Self>,
        pending: Option<ShellWaitEvent>,
    ) -> Option<ShellWaitEvent> {
        let mut event = pending;
        // A cancellation wake can precede an already queued observation.
        for next in events.try_iter() {
            if event.is_none() || matches!(next, ShellWaitEvent::Observed) {
                event = Some(next);
            }
        }
        event
    }
}

/// The sole owner of the process-group signal and direct-child reap.
pub(super) struct Foreground {
    child: Child,
    /// Reports readiness without releasing the child's PID.
    observer: JoinHandle<io::Result<()>>,
    #[cfg(test)]
    hooks: Hooks,
}

/// Per-child gates for forcing otherwise scheduler-dependent interleavings.
#[cfg(test)]
#[derive(Default)]
pub(super) struct Hooks {
    pub before_observe: Option<mpsc::Receiver<()>>,
    pub signals: Option<mpsc::Sender<libc::pid_t>>,
    pub fake_signal: Option<Box<dyn FnMut(libc::pid_t) -> io::Result<()> + Send>>,
    pub before_probe: Option<Box<dyn FnMut() -> io::Result<()> + Send>>,
    pub before_join: Option<mpsc::Sender<()>>,
    pub before_reap: Option<(mpsc::Sender<()>, mpsc::Receiver<()>)>,
}

impl Foreground {
    /// Observe exit without taking ownership of the child away from the
    /// coordinator.
    pub(super) fn start(
        child: Child,
        events: mpsc::Sender<ShellWaitEvent>,
        wake: impl FnOnce() + Send + 'static,
        #[cfg(test)] mut hooks: Hooks,
    ) -> Self {
        let pid = child.id();
        #[cfg(test)]
        let gate = hooks.before_observe.take();
        let observer = thread::spawn(move || {
            #[cfg(test)]
            if let Some(gate) = gate {
                let _ = gate.recv();
            }
            let result = match waitable(pid, 0) {
                Ok(true) => Ok(()),
                Ok(false) => Err(io::Error::other("waitid returned without child exit")),
                Err(error) => Err(error),
            };
            let _ = events.send(ShellWaitEvent::Observed);
            wake();
            result
        });
        Self {
            child,
            observer,
            #[cfg(test)]
            hooks,
        }
    }

    /// Resolve cancellation against kernel state, not the order of wakeups.
    pub(super) fn finish(
        mut self,
        event: ShellWaitEvent,
    ) -> io::Result<(ExitStatus, ShellWaitEvent)> {
        let reason = match self.decide(event) {
            Ok(reason) => reason,
            Err(error) => {
                cleanup_after_failure(self.child, Some(self.observer), &error);
                return Err(error);
            }
        };
        // Even a nonblocking Child::try_wait would release the PID too soon:
        // the observer might not yet have entered its first waitid.
        #[cfg(test)]
        if let Some(tx) = self.hooks.before_join {
            let _ = tx.send(());
        }
        let observation = self
            .observer
            .join()
            .unwrap_or_else(|_| Err(io::Error::other("shell observer panicked")));
        if let Err(error) = observation {
            cleanup_after_failure(self.child, None, &error);
            return Err(error);
        }
        #[cfg(test)]
        if let Some((entered, release)) = self.hooks.before_reap {
            let _ = entered.send(());
            let _ = release.recv();
        }
        Ok((self.child.wait()?, reason))
    }

    fn decide(&mut self, event: ShellWaitEvent) -> io::Result<ShellWaitEvent> {
        if event == ShellWaitEvent::Observed || self.probe()? {
            return Ok(ShellWaitEvent::Observed);
        }
        let pid = self.child.id() as libc::pid_t;
        if let Err(error) = self.signal(-pid) {
            if self.probe()? {
                return Ok(ShellWaitEvent::Observed);
            }
            if error.raw_os_error() != Some(libc::ESRCH) {
                return Err(error);
            }
        }
        // Group success only guarantees delivery to *one* member. A leader
        // that changed credentials may still be live and unsignalable.
        if let Err(error) = self.signal(pid)
            && !self.probe()?
        {
            return Err(error);
        }
        Ok(event)
    }

    fn probe(&mut self) -> io::Result<bool> {
        retry_interrupted(|| {
            #[cfg(test)]
            if let Some(hook) = &mut self.hooks.before_probe {
                hook()?;
            }
            waitid_once(self.child.id(), libc::WNOHANG)
        })
    }

    fn signal(&mut self, target: libc::pid_t) -> io::Result<()> {
        #[cfg(test)]
        if let Some(tx) = &self.hooks.signals {
            let _ = tx.send(target);
        }
        #[cfg(test)]
        if let Some(signal) = &mut self.hooks.fake_signal {
            return signal(target);
        }
        // SAFETY: the unreaped session leader pins both the PID and PGID.
        #[allow(unsafe_code)]
        if unsafe { libc::kill(target, libc::SIGKILL) } == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }
}

// Never stall the output loop on a possibly live producer. On failure only,
// hand eventual reaping to a background worker, preserving join-before-reap.
fn cleanup_after_failure(
    mut child: Child,
    observer: Option<JoinHandle<io::Result<()>>>,
    error: &io::Error,
) {
    if error.raw_os_error() == Some(libc::ECHILD) {
        return;
    }
    thread::spawn(move || {
        if let Some(observer) = observer
            && let Ok(Err(error)) = observer.join()
            && error.raw_os_error() == Some(libc::ECHILD)
        {
            return;
        }
        let _ = child.wait();
    });
}

/// WNOWAIT keeps both a normal exit and a cancellation probe non-consuming.
pub(super) fn waitable(pid: u32, options: libc::c_int) -> io::Result<bool> {
    retry_interrupted(|| waitid_once(pid, options))
}

fn retry_interrupted(mut operation: impl FnMut() -> io::Result<bool>) -> io::Result<bool> {
    loop {
        match operation() {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            result => return result,
        }
    }
}

fn waitid_once(pid: u32, options: libc::c_int) -> io::Result<bool> {
    let mut info = MaybeUninit::<libc::siginfo_t>::zeroed();
    // SAFETY: waitid writes a siginfo for this direct child. Pre-zeroing
    // also covers implementations leaving it untouched on WNOHANG.
    #[allow(unsafe_code)]
    unsafe {
        if libc::waitid(
            libc::P_PID,
            pid as libc::id_t,
            info.as_mut_ptr(),
            libc::WEXITED | libc::WNOWAIT | options,
        ) == 0
        {
            return Ok(info.assume_init_ref().si_pid() != 0);
        }
    }
    Err(io::Error::last_os_error())
}
