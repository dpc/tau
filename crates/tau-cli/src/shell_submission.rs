//! Admission shared by the input loop, staged creates, and the renderer.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use tau_shell_interaction::PreparedExecution;

pub(crate) const SHELL_QUEUE_LIMIT: usize = 32;

/// Owns an attachment's undispatched capacity and its local exit fence.
#[derive(Default, Debug)]
pub(crate) struct ShellAdmission {
    /// Counts reservations held in input, staged create, and renderer queues.
    reserved: AtomicUsize,
    /// Serialize the exit cut with starting and writing an execution.
    paused: Mutex<bool>,
}

impl ShellAdmission {
    /// Reserve capacity before consuming any staged creation options.
    pub(crate) fn reserve(
        self: &Arc<Self>,
        command: PreparedExecution,
    ) -> Result<ShellSubmission, &'static str> {
        self.reserved
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |reserved| {
                (reserved < SHELL_QUEUE_LIMIT).then_some(reserved + 1)
            })
            .map_err(|_| "interactive shell queue is full; command was not sent")?;
        Ok(ShellSubmission {
            command,
            reservation: Arc::new(ShellReservation(self.clone())),
        })
    }

    /// Fence new dispatch when the user commits to shutdown; release the fence
    /// only if a failed detach restores the interactive terminal.
    pub(crate) fn set_paused(&self, paused: bool) {
        *self.paused.lock().expect("shell admission mutex poisoned") = paused;
    }

    /// Keep this guard through the execute write to fence it against local
    /// exit.
    pub(crate) fn dispatch_guard(&self) -> Option<MutexGuard<'_, bool>> {
        let paused = self.paused.lock().expect("shell admission mutex poisoned");
        if *paused { None } else { Some(paused) }
    }
}

#[derive(Debug)]
struct ShellReservation(Arc<ShellAdmission>);

impl Drop for ShellReservation {
    fn drop(&mut self) {
        self.0.reserved.fetch_sub(1, Ordering::Relaxed);
    }
}

/// A frozen execution with one attachment queue slot reserved until dispatch.
#[derive(Clone, Debug)]
pub(crate) struct ShellSubmission {
    /// Executor identity and original syntax selected before any agent
    /// creation.
    pub(crate) command: PreparedExecution,
    /// The slot is returned on dispatch, cancellation, or create invalidation.
    reservation: Arc<ShellReservation>,
}

impl PartialEq for ShellSubmission {
    fn eq(&self, other: &Self) -> bool {
        self.command == other.command && Arc::ptr_eq(&self.reservation, &other.reservation)
    }
}
