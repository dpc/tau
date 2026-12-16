//! Content-free OSC 7501 pane state, sent to the immediate terminal.

/// The interactive Tau program's current pane status.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProgramStatus {
    /// No active work or outstanding attention.
    Idle,
    /// Work is in progress or waiting for a self-resolving event.
    Working,
    /// Progress requires external intervention.
    Blocked,
    /// The selected agent reported completion and settled.
    Done,
}

impl ProgramStatus {
    /// Returns a complete OSC 7501 root record (Rex protocol rev 0.4).
    pub(super) fn sequence(self) -> &'static [u8] {
        match self {
            Self::Idle => b"\x1b]7501;state=idle:app=tau\x1b\\",
            Self::Working => b"\x1b]7501;state=working:app=tau\x1b\\",
            Self::Blocked => b"\x1b]7501;state=blocked:app=tau\x1b\\",
            Self::Done => b"\x1b]7501;state=done:app=tau\x1b\\",
        }
    }
}

/// Coalesces pane state independently of one-shot terminal effects.
#[derive(Default)]
pub(super) struct ProgramStatusOutput {
    /// Whether this writer represents an interactive terminal.
    pub(super) enabled: bool,
    /// Latest state requested by the UI (none until its replay boundary).
    pub(super) desired: Option<ProgramStatus>,
    /// Last update captured by the sole writer, or none after output handoff.
    sent: Option<ProgramStatus>,
}

impl ProgramStatusOutput {
    /// Captures a changed record for the next frame.
    pub(super) fn take_update(&mut self) -> Option<ProgramStatus> {
        let desired = self.desired?;
        (self.sent.replace(desired) != Some(desired)).then_some(desired)
    }

    /// Hides a visible glyph on release and invalidates the output cache.
    pub(super) fn release(&mut self) -> Option<ProgramStatus> {
        match self.sent.take() {
            Some(status) if status != ProgramStatus::Idle => Some(ProgramStatus::Idle),
            _ => None,
        }
    }
}
