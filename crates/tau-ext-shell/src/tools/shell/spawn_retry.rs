//! Bounded retries for transient failures before a model shell starts.

use std::io;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use crate::shell_process::ShellProcess;

/// Starts a freshly prepared shell on each attempt; a child is never replayed.
/// Returns `None` if explicit cancellation is received before an attempt.
pub(super) fn spawn_model_shell(
    cancel: Option<&mpsc::Receiver<()>>,
    mut spawn: impl FnMut() -> io::Result<ShellProcess>,
) -> io::Result<Option<ShellProcess>> {
    let mut delays = [25, 50, 100].into_iter().map(Duration::from_millis);
    loop {
        if cancel.is_some_and(|rx| rx.try_recv().is_ok()) {
            return Ok(None);
        }
        let error = match spawn() {
            Ok(child) => return Ok(Some(child)),
            Err(error) if spawn_error_is_transient(&error) => error,
            Err(error) => return Err(error),
        };
        let Some(delay) = delays.next() else {
            return Err(error);
        };
        if cancelled_during_delay(cancel, delay) {
            return Ok(None);
        }
    }
}

fn spawn_error_is_transient(error: &io::Error) -> bool {
    #[cfg(unix)]
    {
        // Fork/exec resource contention or an executable open for writing.
        matches!(error.raw_os_error(), Some(libc::EAGAIN | libc::ETXTBSY))
    }
    #[cfg(not(unix))]
    {
        let _ = error;
        false
    }
}

fn cancelled_during_delay(cancel: Option<&mpsc::Receiver<()>>, delay: Duration) -> bool {
    let deadline = Instant::now() + delay;
    if let Some(rx) = cancel {
        match rx.recv_timeout(delay) {
            Ok(()) => return true,
            Err(mpsc::RecvTimeoutError::Timeout) => return false,
            // A closed channel is not a cancellation request.
            Err(mpsc::RecvTimeoutError::Disconnected) => {}
        }
    }
    std::thread::sleep(deadline.saturating_duration_since(Instant::now()));
    false
}
