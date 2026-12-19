//! Process-local authority for redraw-synchronization waiters.

/// Identifies the redraw completion a synchronous terminal caller awaits.
///
/// This authority starts at zero and retains the ordinary-add overflow behavior
/// of synchronous redraw requests. It is never serialized.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, Default, Eq, Ord, PartialEq, PartialOrd)]
pub(super) struct RedrawSyncGeneration(
    /// Process-local scalar retained by the terminal redraw owner.
    u64,
);

impl RedrawSyncGeneration {
    /// Advances redraw synchronization authority with the existing ordinary-add
    /// overflow policy.
    pub(super) fn advance(&mut self) {
        self.0 += 1;
    }
}
