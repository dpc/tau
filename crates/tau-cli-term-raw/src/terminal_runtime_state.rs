//! Owns terminal dimensions, redraw coordination, and lifecycle flags.

use crate::redraw_sync_generation::RedrawSyncGeneration;
use crate::{CursorShape, OutputFailure};

/// Terminal dimensions, redraw coordination, and lifecycle flags.
pub(super) struct TerminalRuntimeState {
    /// Experimental OSC 508 negotiation, absent by default.
    pub(super) accessibility: Option<Box<crate::osc508::Session>>,
    /// One attachment-local clipboard reservation, including download and ACK.
    pub(super) clipboard_export: Option<crate::clipboard_export::ClipboardExport>,
    /// Latest tracked export status, independent of agent output snapshots.
    pub(super) clipboard_export_status: Option<String>,
    /// An admitted packet retains sole export ownership until its flush
    /// returns.
    pub(super) clipboard_export_inflight: bool,
    /// Current terminal width in columns.
    pub(super) width: usize,
    /// Current terminal height in rows.
    pub(super) height: usize,
    /// Cursor shape when modal editing is disabled.
    pub(super) configured_cursor_shape: CursorShape,
    /// Set by `Term::drop` to signal the redraw thread to exit.
    pub(super) shutdown: bool,
    /// Set by another UI owner or virtual input disconnect to ask the blocking
    /// input loop to return sticky EOF.
    pub(super) input_shutdown: bool,
    /// First reported renderer write or flush failure for this attachment.
    ///
    /// Once set, the redraw owner exits without performing another normal
    /// write.
    pub(super) output_failure: Option<OutputFailure>,
    /// Set while the terminal is released to an external program.
    /// The redraw thread must not write to stdout in this state.
    pub(super) external_paused: bool,
    /// Input was safely released for normal quit, not an external canvas;
    /// shutdown must preserve the final render and cursor-below-content step.
    pub(super) exit_prepared: bool,
    /// Set by `resume_after_external` (and similar) to force the next redraw to
    /// wipe its `Screen` cache and repaint from scratch. The redraw loop
    /// reads-and-clears this flag.
    pub(super) invalidate_screen: bool,
    /// Latest requested redraw synchronization generation.
    ///
    /// Callers bump this generation; the redraw thread copies it into
    /// `sync_completed` atomically with going idle, immediately before blocking
    /// on receive.
    pub(super) sync_requested: RedrawSyncGeneration,
    /// Latest completed redraw synchronization generation.
    pub(super) sync_completed: RedrawSyncGeneration,
    /// Non-model terminal side effects waiting for the redraw thread's next
    /// pass. Producers use narrow typed APIs on `TermHandle`, so callers cannot
    /// inject arbitrary cursor movement or clear-screen escapes behind the
    /// renderer's back.
    pub(super) pending_raw: Vec<String>,
    /// Current and last transmitted pane status.
    pub(super) program_status: crate::program_status::ProgramStatusOutput,
    /// Private clipboard controls for the sole writer; may contain a paste
    /// grant. Kept separate from unrelated live-only output effects for
    /// handoff cleanup.
    pub(super) clipboard_control: Vec<u8>,
    /// Nested redraw suppression depth used while the CLI renderer updates an
    /// off-screen agent transcript snapshot.
    pub(super) redraw_suppression: u32,
    /// Whether a redraw arrived while notifications were suppressed. The
    /// outermost suppression guard flushes this request when it drops.
    pub(super) redraw_dirty_while_suppressed: bool,
    /// Maximum persistent-history/log rows replayed during a full redraw.
    /// Older rows are omitted after clearing scrollback so slow terminals do
    /// not receive an unbounded transcript.
    pub(super) redraw_history_size: usize,
    /// Number of full renders performed since creation.
    pub(super) full_render_count: u64,
}

impl TerminalRuntimeState {
    /// Retires the export and replaces its status row, or returns a standalone
    /// notice for a caller that did not request a row.
    pub(super) fn finish_clipboard_export(&mut self, notice: impl Into<String>) -> Option<String> {
        let export = self.clipboard_export.take()?;
        let notice = notice.into();
        if export.show_status {
            self.clipboard_export_status = Some(notice);
            None
        } else {
            Some(notice)
        }
    }

    /// Revokes the current export, preserving uncertainty after commit.
    pub(super) fn stop_clipboard_export(&mut self) -> Option<String> {
        let notice = self.clipboard_export.as_ref()?.cancelled_notice();
        self.finish_clipboard_export(notice)
    }

    /// Creates terminal runtime state for the supplied dimensions.
    pub(super) fn new(width: usize, height: usize) -> Self {
        Self {
            clipboard_export: None,
            clipboard_export_status: None,
            clipboard_export_inflight: false,
            width,
            height,
            configured_cursor_shape: CursorShape::Bar,
            shutdown: false,
            input_shutdown: false,
            output_failure: None,
            external_paused: false,
            exit_prepared: false,
            invalidate_screen: false,
            sync_requested: RedrawSyncGeneration::default(),
            sync_completed: RedrawSyncGeneration::default(),
            pending_raw: Vec::new(),
            program_status: Default::default(),
            clipboard_control: Vec::new(),
            accessibility: None,
            redraw_suppression: 0,
            redraw_dirty_while_suppressed: false,
            redraw_history_size: usize::MAX,
            full_render_count: 0,
        }
    }
}
