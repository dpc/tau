//! Terminal prompt with async output support.
//!
//! Renders directly to the normal terminal buffer (no alternate screen)
//! so the terminal's native scrollback is preserved. See `README.md`
//! in this crate for the full rendering strategy.
//!
//! Three rendering paths (see `README.md`):
//! - **Differential update** — common case, diffs visible viewport via
//!   [`Screen`]
//! - **Scrolling render** — on overflow, diffs a suffix rebased at the prior
//!   viewport and renders in order; `\r\n` at the bottom pushes content into
//!   scrollback without materializing older hidden history
//! - **Full render** — on resize/invalidation, clears screen + scrollback and
//!   replays the capped log/history suffix plus fixed tail without rubber

mod block_layout_state;
mod osc508;
mod output_block;
pub use osc508::CompletionOption;
pub use output_block::OutputBlock;
mod clipboard_export;
mod clipboard_export_handle;
mod clipboard_export_limit;
mod clipboard_fence;
mod clipboard_file_name;
mod clipboard_files;
mod clipboard_paste;
mod modal;
mod pending_paste;
pub use clipboard_export_limit::ClipboardExportLimit;
pub use clipboard_file_name::ClipboardFileName;
pub use clipboard_files::{ClipboardFiles, PasteBlob};
pub use clipboard_paste::PasteContent;
mod presentation_mutation_generation;
mod program_status;
pub use program_status::ProgramStatus;
mod presentation_observation_state;
mod prompt_editor_state;
mod redraw_sync_generation;
mod renderer_delivery_id;
mod terminal_history_generation;
mod terminal_runtime_state;

use std::cell::{Cell as LocalCell, RefCell};
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{self, BufWriter, IsTerminal, Write};
use std::sync::mpsc::RecvTimeoutError;
use std::sync::{Arc, Mutex, MutexGuard, atomic as path_std_sync_atomic};
use std::thread::{self, JoinHandle};
use std::time::Duration;
use std::{sync as path_std_sync, time as path_std_time};

use base64::engine as path_base64_engine;
use crossterm::cursor as path_crossterm_cursor;
const PROMPT_INPUT_MAX_HEIGHT_PERCENT: usize = 33;
/// Maximum number of nonempty drafts retained for one terminal attachment.
const INPUT_HISTORY_MAX_ENTRIES: usize = 1000;
/// Maximum primary UTF-8 text retained for one terminal attachment's drafts.
const INPUT_HISTORY_MAX_BYTES: usize = 16 * 1024 * 1024;
const STALL_WARNING_INTERVAL: Duration = Duration::from_secs(5);
/// How long a real-terminal helper polls for a complete input event.
const REAL_READER_SLICE: Duration = Duration::from_millis(25);
/// How soon to retry admission once the helper has reported its result.
const REAL_READER_RETIRE_RETRY: Duration = Duration::from_millis(1);
/// Maximum retained ordinary events during one bounded handoff attempt.
const HANDOFF_INPUT_MAX_EVENTS: usize = 4096;
/// Maximum staged paste/event bytes, plus the single event crossing the cap.
const HANDOFF_INPUT_MAX_BYTES: usize = 16 * 1024 * 1024;
/// Decision budget; does not cancel output syscalls or unfinished parser work.
const HANDOFF_DECISION_BUDGET: Duration = Duration::from_secs(2);
static STALL_WARNING_LIMITER: Mutex<StallWarningLimiter> =
    Mutex::new(StallWarningLimiter { last: None });

/// Independent raw-input history retention limits for one attachment.
#[derive(Clone, Copy)]
struct InputHistoryLimits {
    /// Maximum retained nonempty drafts.
    max_entries: usize,
    /// Maximum retained primary UTF-8 bytes.
    max_bytes: usize,
}

/// Limits repeated slow-stage warnings across terminal operations.
struct StallWarningLimiter {
    /// Most recent admitted warning timestamp.
    last: Option<std::time::Instant>,
}

impl StallWarningLimiter {
    /// Admits the first warning in each fixed minimum interval.
    fn admit(&mut self, now: std::time::Instant) -> bool {
        if self
            .last
            .is_some_and(|last| now.duration_since(last) < STALL_WARNING_INTERVAL)
        {
            return false;
        }
        self.last = Some(now);
        true
    }
}

fn admit_stall_warning() -> bool {
    STALL_WARNING_LIMITER
        .lock()
        .expect("stall warning mutex poisoned")
        .admit(path_std_time::Instant::now())
}

use block_layout_state::{ActiveLayout, BlockLayoutState};
use crossterm::cursor::{MoveToColumn, MoveUp, SetCursorStyle};
use crossterm::event::{
    self, DisableMouseCapture, Event as CtEvent, KeyCode, KeyEvent, KeyEventKind, KeyModifiers,
    KeyboardEnhancementFlags, PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
};
use crossterm::style::Print;
use crossterm::{QueueableCommand, terminal};
use presentation_observation_state::{
    CapturedPresentationObservations, PresentationObservationState,
};
pub use presentation_observation_state::{
    OpaquePresentationFact, PresentationInvalidation, PresentationObservationKey,
};
use prompt_editor_state::PromptEditorState;
use redraw_sync_generation::RedrawSyncGeneration;
pub use renderer_delivery_id::RendererDeliveryId;
pub use tau_term_screen::{
    Align, BlockId, Cell, CellRow, Color, PriorityLine, PriorityLineAlignment,
    PriorityLinePriority, PriorityLineTruncation, Span, Style, StyledBlock, StyledText,
    TwoLineElision, sanitize_hyperlink_target,
};
use tau_term_screen::{
    Screen, display_width, layout_block, layout_lines, next_grapheme_boundary,
    previous_grapheme_boundary, truncate_to_width,
};
use terminal_history_generation::TerminalHistoryGeneration;
use terminal_runtime_state::TerminalRuntimeState;
use unicode_segmentation::UnicodeSegmentation;

type NamedActionHandler = fn(&Term) -> Option<Event>;

// Shared source of truth for raw named actions. Keep this table in sync with
// built-in keybindings and any user-facing binding documentation when adding or
// removing actions.
const NAMED_ACTIONS: &[(&str, NamedActionHandler)] = &[
    ("accept-completion", Term::accept_completion_event),
    ("backtab", Term::backtab_action),
    ("clear-prompt", Term::clear_prompt_action),
    (
        "clear-or-cancel-prompt",
        Term::clear_or_cancel_prompt_action,
    ),
    ("cursor-down", Term::cycle_or_move_down),
    ("cursor-end", Term::move_cursor_end_action),
    ("cursor-left", Term::move_cursor_left_action),
    ("cursor-right", Term::move_cursor_right_action),
    ("cursor-start", Term::move_cursor_start_action),
    ("cursor-up", Term::cycle_or_move_up),
    ("delete-backward", Term::delete_backward_action),
    ("delete-forward", Term::delete_forward_action),
    ("dismiss-completion", Term::dismiss_completion_event),
    ("escape", Term::escape_action),
    ("kill-to-start", Term::kill_to_start_action),
    ("kill-word-left", Term::kill_word_left_action),
    ("move-down", Term::move_cursor_down_action),
    ("move-up", Term::move_cursor_up_action),
    ("prompt-eof", Term::prompt_eof_action),
    (
        "select-completion-next",
        Term::select_completion_next_action,
    ),
    (
        "select-completion-previous",
        Term::select_completion_previous_action,
    ),
];

fn named_action_handler(action: &str) -> Option<NamedActionHandler> {
    NAMED_ACTIONS
        .iter()
        .find_map(|(name, handler)| (*name == action).then_some(*handler))
}

/// Cursor shape requested for the prompt while Tau owns raw mode.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CursorShape {
    /// Thin vertical cursor bar.
    Bar,
    /// Solid block cursor.
    Block,
}

impl CursorShape {
    fn crossterm_style(self) -> crossterm::cursor::SetCursorStyle {
        match self {
            Self::Bar => path_crossterm_cursor::SetCursorStyle::SteadyBar,
            Self::Block => path_crossterm_cursor::SetCursorStyle::SteadyBlock,
        }
    }
}

/// Initial terminal behavior selected before Tau acquires the terminal.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TerminalOptions {
    /// Cursor shape Tau uses in nonmodal editing.
    pub cursor_shape: CursorShape,
    /// Start with selection-first prompt editing and a bar cursor.
    pub helix_dpc: bool,
    /// Whether mouse activity remains enabled for the CLI UI.
    ///
    /// When false, the raw terminal layer explicitly disables terminal mouse
    /// reporting while Tau owns the terminal. The terminal then handles mouse
    /// activity natively instead of sending it to Tau.
    pub mouse: bool,
}

impl Default for TerminalOptions {
    fn default() -> Self {
        Self {
            cursor_shape: CursorShape::Bar,
            helix_dpc: false,
            mouse: true,
        }
    }
}

/// A single completion candidate surfaced by a [`CompletionSource`].
#[derive(Clone, Debug)]
pub struct Candidate {
    /// Text shown in the menu's left column.
    pub label: String,
    /// Keep both ends of the label visible when fitting the menu.
    pub middle_fit_label: bool,
    /// Description shown to the right of the label.
    pub description: String,
    /// Buffer contents to install when this candidate is selected for preview.
    pub replacement: String,
    /// UTF-8 byte offset at which to place the prompt cursor in `replacement`.
    pub cursor: usize,
    /// Optional buffer replacement installed only when the user accepts this
    /// candidate instead of merely previewing it.
    pub acceptance: Option<CompletionAcceptance>,
}

/// A candidate's whole-buffer replacement and cursor position at acceptance.
#[derive(Clone, Debug)]
pub struct CompletionAcceptance {
    /// Buffer contents to install when the user accepts the candidate.
    pub replacement: String,
    /// UTF-8 byte offset at which to place the prompt cursor in `replacement`.
    pub cursor: usize,
}

/// Builds the candidate list for the current buffer.
///
/// Called on every buffer mutation (typing, paste, backspace) and on explicit
/// terminal-owned refresh requests. An empty result closes the completion menu;
/// a non-empty result opens it (or refreshes it if already open).
pub trait CompletionSource: Send + Sync {
    /// Returns whole-buffer completion candidates for `buffer`.
    ///
    /// `cursor` is a UTF-8 byte offset into `buffer`, clamped to a grapheme
    /// boundary by the prompt before this hook is called. The hook runs
    /// synchronously on the input-event path, so implementations should avoid
    /// blocking work. Previewing a returned candidate replaces the entire
    /// prompt buffer with [`Candidate::replacement`] and places the cursor
    /// at [`Candidate::cursor`]. Accepting it uses
    /// [`Candidate::acceptance`] when present, otherwise it retains the
    /// preview. Sources must provide UTF-8 byte offsets on
    /// extended-grapheme boundaries no larger than their replacement
    /// lengths; malformed candidates are omitted.
    fn candidates(&self, buffer: &str, cursor: usize) -> Vec<Candidate>;
}

impl<F> CompletionSource for F
where
    F: Fn(&str, usize) -> Vec<Candidate> + Send + Sync,
{
    fn candidates(&self, buffer: &str, cursor: usize) -> Vec<Candidate> {
        (self)(buffer, cursor)
    }
}

/// Read-only snapshot of the completion menu state.
#[derive(Clone, Debug)]
pub struct CompletionView {
    /// Candidates currently displayed in menu order.
    pub candidates: Vec<Candidate>,
    /// Candidate currently previewed in the input buffer, if any.
    pub selected: Option<usize>,
}

#[derive(Clone)]
struct PromptSnapshot {
    buffer: String,
    cursor: usize,
}

#[derive(Clone)]
struct PromptDraft {
    /// Register policy follows this draft across navigation and undo.
    copy_blocked: bool,
    buffer: String,
    cursor: usize,
    undo: Vec<PromptSnapshot>,
    redo: Vec<PromptSnapshot>,
}

impl PromptDraft {
    fn submitted(buffer: String) -> Self {
        let cursor = buffer.len();
        Self {
            copy_blocked: false,
            buffer,
            cursor,
            undo: Vec::new(),
            redo: Vec::new(),
        }
    }
}

/// One draft navigable through prompt history with its retained-source link.
struct HistoryNavEntry {
    /// Draft content and local undo/redo state shown at this navigation slot.
    draft: PromptDraft,
    /// Original retained history position, absent for queued and new WIP
    /// drafts.
    source_index: Option<usize>,
}

/// State for input-history navigation. Present only while Up/Down
/// has recalled a previous line and the user hasn't submitted or
/// dismissed yet.
struct HistoryNav {
    /// Snapshot of retained entries plus queued/WIP drafts. Editing in history
    /// mode mutates the selected entry's draft and retained source.
    entries: Vec<HistoryNavEntry>,
    /// Current position within `entries`.
    index: usize,
}

/// State for an open completion menu.
struct CompletionMenu {
    /// Lookup interaction, retained across preview cycling.
    source_generation: u64,
    candidates: Vec<Candidate>,
    /// `None` = menu open but no preview (buffer == `original_buffer`);
    /// `Some(i)` = candidate `i` is previewed in the buffer.
    selected: Option<usize>,
    original_buffer: String,
    original_cursor: usize,
}

/// Mutable state shared between the input loop, redraw thread, and
/// any [`TermHandle`] holders.
struct SharedState {
    /// Rendered output blocks and their placement around the prompt.
    layout: BlockLayoutState,
    /// Prompt contents, editing history, and prompt-local viewport state.
    editor: PromptEditorState,
    /// Terminal dimensions, redraw coordination, and lifecycle flags.
    terminal: TerminalRuntimeState,
    /// Bounded selected-mutation correlation captured with redraw preparation.
    presentation_observations: PresentationObservationState,
    /// Actual redraw-loop failure timing retained for focused test assertions.
    #[cfg(test)]
    presentation_failure_test_records: Vec<(&'static str, u128, usize, u64)>,
    /// Optional small retention limits for focused cross-crate tests.
    #[cfg(any(test, feature = "history-retention-test-support"))]
    input_history_limit_override: Option<InputHistoryLimits>,
}

impl SharedState {
    fn new(width: usize, height: usize, left_prompt: StyledText) -> Self {
        Self {
            layout: BlockLayoutState::new(),
            editor: PromptEditorState::new(left_prompt),
            terminal: TerminalRuntimeState::new(width, height),
            presentation_observations: PresentationObservationState::new(),
            #[cfg(test)]
            presentation_failure_test_records: Vec::new(),
            #[cfg(any(test, feature = "history-retention-test-support"))]
            input_history_limit_override: None,
        }
    }

    /// Invalidates guarded asynchronous completion refreshes from older input
    /// interactions.
    fn advance_completion_generation(&mut self) {
        self.editor.retired_preview = None;
        self.editor.completion_generation = self.editor.completion_generation.wrapping_add(1);
    }

    fn alloc_id(&mut self) -> BlockId {
        let id = BlockId(self.layout.next_id);
        self.layout.next_id += 1;
        id
    }

    fn mark_history_dirty_from(&mut self, entry: usize) {
        self.layout.history_generation.advance();
        self.layout.history_dirty_from = Some(
            self.layout
                .history_dirty_from
                .map_or(entry, |dirty| dirty.min(entry)),
        );
    }

    fn add_history_ref(&mut self, id: BlockId) {
        *self.layout.history_refs.entry(id).or_insert(0) += 1;
    }

    fn append_history(&mut self, id: BlockId) {
        let appended_at = self.layout.history.len();
        self.layout.history.push(id);
        self.add_history_ref(id);
        self.mark_history_dirty_from(appended_at);
    }

    fn remove_history_refs(&mut self, id: BlockId, count: usize) {
        if count == 0 {
            return;
        }
        if let Some(existing) = self.layout.history_refs.get_mut(&id) {
            if *existing <= count {
                self.layout.history_refs.remove(&id);
            } else {
                *existing -= count;
            }
        }
    }

    fn rebuild_history_refs(&mut self) {
        self.layout.history_refs.clear();
        for &id in &self.layout.history {
            *self.layout.history_refs.entry(id).or_insert(0) += 1;
        }
        self.mark_history_dirty_from(0);
    }

    fn block_in_history(&self, id: BlockId) -> bool {
        self.layout.history_refs.contains_key(&id)
    }

    /// Returns whether a block contributes to any rendered output zone.
    fn block_is_visible(&self, id: BlockId) -> bool {
        self.block_in_history(id)
            || self.layout.above_active.contains(&id)
            || self.layout.above_sticky.contains(&id)
            || self.layout.suggestions.contains(&id)
            || self.layout.below.contains(&id)
    }

    /// Removes one block and every one of its rendered-zone references.
    fn remove_block(&mut self, id: BlockId, observe_delta: bool) -> (bool, Option<OutputBlock>) {
        let presentation_changed = observe_delta && self.block_is_visible(id);
        let removed_block = self.layout.blocks.remove(&id);
        let existed = removed_block.is_some();
        let debug_id = self.layout.block_debug_ids.remove(&id);

        // `history_refs` is the authoritative membership index. Queued/live
        // blocks occupy an active zone but not persistent history, so skipping
        // this scan is both safe and keeps their removal independent of
        // transcript length.
        if self.block_in_history(id) {
            #[cfg(test)]
            {
                self.layout.history_removal_scan_entries += self.layout.history.len();
            }
            let removal = remove_all_from_zone(&mut self.layout.history, id);
            let indexed_refs = self
                .layout
                .history_refs
                .get(&id)
                .copied()
                .expect("history membership index must contain referenced block");
            debug_assert_eq!(
                removal.count, indexed_refs,
                "history membership index must exactly count duplicate references"
            );
            self.remove_history_refs(id, removal.count);
            self.mark_history_dirty_from(
                removal
                    .first_index
                    .expect("history membership index must imply one matching entry"),
            );
        }

        remove_all_from_zone(&mut self.layout.above_active, id);
        remove_all_from_zone(&mut self.layout.above_sticky, id);
        remove_all_from_zone(&mut self.layout.suggestions, id);
        remove_all_from_zone(&mut self.layout.below, id);
        tracing::trace!(target: "tau_cli_term_raw::blocks", ?id, ?debug_id, existed, "remove block");
        (presentation_changed, removed_block)
    }

    fn current_snapshot(&self) -> PromptSnapshot {
        PromptSnapshot {
            buffer: self.editor.buffer.clone(),
            cursor: self.editor.cursor,
        }
    }

    fn current_draft(&self) -> PromptDraft {
        PromptDraft {
            copy_blocked: self.editor.modal.copy_blocked,
            buffer: self.editor.buffer.clone(),
            cursor: self.editor.cursor,
            undo: self.editor.current_undo.clone(),
            redo: self.editor.current_redo.clone(),
        }
    }

    /// Evicts the oldest draft prefix until the retained history is a bounded
    /// newest suffix of nonempty primary prompt text.
    fn limit_input_history(&mut self) {
        let limits = self.input_history_limits();
        let recalled_source = self.editor.last_submitted_recalled_source;
        let mut retained_source = None;
        let mut original_entries = 0;
        let mut retained_entries = 0;
        self.editor.input_history.retain(|draft| {
            let retain = !draft.buffer.is_empty() && draft.buffer.len() <= limits.max_bytes;
            if retain && recalled_source == Some(original_entries) {
                retained_source = Some(retained_entries);
            }
            original_entries += 1;
            retained_entries += usize::from(retain);
            retain
        });
        if self.editor.input_history.len() != original_entries {
            self.editor.history_nav = None;
        }
        self.editor.last_submitted_recalled_source = retained_source;

        let mut retained_bytes = 0;
        let mut retained_start = self.editor.input_history.len();
        for (retained_entries, (index, draft)) in self
            .editor
            .input_history
            .iter()
            .enumerate()
            .rev()
            .enumerate()
        {
            if retained_entries == limits.max_entries
                || draft.buffer.len() > limits.max_bytes - retained_bytes
            {
                break;
            }
            retained_bytes += draft.buffer.len();
            retained_start = index;
        }
        if retained_start == 0 {
            return;
        }

        self.editor.input_history.drain(..retained_start);
        self.editor.history_nav = None;
        self.editor.last_submitted_recalled_source = self
            .editor
            .last_submitted_recalled_source
            .and_then(|index| index.checked_sub(retained_start));
    }

    /// Returns production limits or a focused test's intentionally small pair.
    fn input_history_limits(&self) -> InputHistoryLimits {
        #[cfg(any(test, feature = "history-retention-test-support"))]
        if let Some(limits) = self.input_history_limit_override {
            return limits;
        }
        InputHistoryLimits {
            max_entries: INPUT_HISTORY_MAX_ENTRIES,
            max_bytes: INPUT_HISTORY_MAX_BYTES,
        }
    }

    /// Takes the current undo state into a submitted history entry.
    ///
    /// Submission clears the live prompt, so moving these stacks preserves raw
    /// history semantics without cloning snapshots that a higher layer may
    /// immediately replace with a canonical submitted draft.
    fn take_submitted_draft(&mut self) -> PromptDraft {
        PromptDraft {
            copy_blocked: self.editor.modal.copy_blocked,
            buffer: self.editor.buffer.clone(),
            cursor: self.editor.cursor,
            undo: std::mem::take(&mut self.editor.current_undo),
            redo: std::mem::take(&mut self.editor.current_redo),
        }
    }

    fn load_draft(&mut self, draft: PromptDraft) {
        self.editor.modal.copy_blocked = draft.copy_blocked;
        self.editor.buffer = draft.buffer;
        self.editor.current_undo = draft.undo;
        self.editor.current_redo = draft.redo;
        self.write_cursor_keep_sticky(draft.cursor.min(self.editor.buffer.len()));
    }

    fn record_undo(&mut self) {
        self.editor.current_undo.push(self.current_snapshot());
        self.editor.current_redo.clear();
    }

    /// Installs a replacement buffer after its caller verifies editor
    /// ownership.
    fn replace_buffer(&mut self, text: String, cursor: usize) {
        self.editor.revision = self.editor.revision.wrapping_add(1);
        self.advance_completion_generation();
        let new_cursor = clamp_cursor_to_grapheme_boundary(&text, cursor);
        self.editor.buffer = text;
        let abandoned_history_nav = self.editor.history_nav.take().is_some();
        self.editor.completion = None;
        self.editor.current_undo.clear();
        self.editor.current_redo.clear();
        self.write_cursor(new_cursor);
        if abandoned_history_nav {
            self.limit_input_history();
        }
    }

    /// Retire the previous token range under the same lock as the edit
    /// so concurrent retirement cannot restore over it.
    fn finish_buffer_edit(&mut self) {
        self.editor.retired_preview = None;
        self.editor.completion = None;
        self.sync_history_slot(true);
    }

    /// Preserve live WIP, but only mirror safe copies into recalled slots.
    /// Neither retained history nor revisiting the slot may recover raw text
    /// or an undo snapshot from an abandoned sensitive edit.
    fn sync_history_slot(&mut self, mirror_source: bool) {
        let Some(nav) = self.editor.history_nav.as_ref() else {
            return;
        };
        let source_index = nav.entries[nav.index].source_index;
        let draft = if source_index.is_some() {
            self.editor.history_projection(|| self.current_draft())
        } else {
            Some(self.current_draft())
        };
        let Some(draft) = draft else {
            return;
        };
        let nav = self.editor.history_nav.as_mut().expect("active history");
        let entry = &mut nav.entries[nav.index];
        if mirror_source
            && let Some(source_index) = source_index
            && let Some(source) = self.editor.input_history.get_mut(source_index)
        {
            *source = draft.clone();
        }
        entry.draft = draft;
    }

    /// Visual `(row, col)` of the cursor against the current buffer.
    /// Row 0 starts after the left prompt, so `col` on row 0 is offset
    /// by the prompt width.
    fn visual_cursor_position(&self) -> (usize, usize) {
        let width = self.terminal.width.max(1);
        let left_cols = self.editor.prompt_width(width);
        buffer_position_for_byte(&self.editor.buffer, self.editor.cursor, width, left_cols)
    }

    /// Last visual row index of the current buffer.
    fn last_visual_row(&self) -> usize {
        let width = self.terminal.width.max(1);
        let left_cols = self.editor.prompt_width(width);
        let (max_row, _) = buffer_end_position(&self.editor.buffer, width, left_cols);
        max_row
    }

    /// Byte offset within the current buffer that lands the cursor at
    /// the given visual `(row, col)`. Clamps to the nearest reachable
    /// position.
    fn cursor_byte_at(&self, target_row: usize, target_col: usize) -> usize {
        let width = self.terminal.width.max(1);
        let left_cols = self.editor.prompt_width(width);
        byte_offset_for_buffer_position(
            &self.editor.buffer,
            target_row,
            target_col,
            width,
            left_cols,
        )
    }

    /// Visual column to use for the next vertical motion: returns the
    /// sticky column if one is set, otherwise captures the current
    /// cursor's visual column and stores it as sticky.
    fn vertical_target_col(&mut self) -> usize {
        if let Some(col) = self.editor.sticky_col {
            return col;
        }
        let (_, col) = self.visual_cursor_position();
        self.editor.sticky_col = Some(col);
        col
    }

    /// Nonmodal cursor changes also discard any pending command or selection.
    fn write_cursor(&mut self, new_cursor: usize) {
        self.editor.sticky_col = None;
        self.write_cursor_keep_sticky(new_cursor);
    }

    /// Vertical motion and history navigation retain the preferred column.
    fn write_cursor_keep_sticky(&mut self, new_cursor: usize) {
        let cursor = if self.editor.modal.enabled() {
            clamp_cursor_to_grapheme_boundary(&self.editor.buffer, new_cursor)
        } else {
            new_cursor
        };
        self.editor
            .modal
            .reset(cursor, self.editor.buffer.is_empty());
        self.write_selection_head_keep_sticky(cursor);
    }

    /// Insertion can join a following mark. Continue typing after the new
    /// cluster.
    fn write_after_insertion(&mut self, end: usize) {
        let cursor = if 0 < end && end < self.editor.buffer.len() {
            next_grapheme_boundary(&self.editor.buffer, end - 1)
        } else {
            end
        };
        self.editor.modal.reset(cursor, false);
        self.write_selection_head(cursor);
    }

    /// Commit an aligned head without disturbing the command's anchor or mode.
    fn write_selection_head(&mut self, head: usize) {
        self.editor.sticky_col = None;
        self.write_selection_head_keep_sticky(head);
    }

    fn write_selection_head_keep_sticky(&mut self, head: usize) {
        self.editor.observe_register_policy();
        self.editor.cursor = head;
        self.ensure_input_cursor_visible();
    }

    fn prompt_cursor_shape(&self) -> CursorShape {
        if self.editor.modal.enabled() {
            CursorShape::Bar
        } else {
            self.terminal.configured_cursor_shape
        }
    }

    fn input_visible_rows(&self) -> usize {
        let total_rows = self.last_visual_row() + 1;
        let cap_rows = prompt_input_max_rows(self.terminal.height);
        let indicator_rows = prompt_scroll_indicator_rows(
            self.editor.show_prompt_scroll_indicator || self.editor.modal.enabled(),
            !self.editor.buffer.is_empty(),
            total_rows,
            cap_rows,
        );
        prompt_editable_rows(total_rows, cap_rows, indicator_rows)
    }

    fn ensure_input_cursor_visible(&mut self) {
        let (cursor_row, _) = self.visual_cursor_position();
        let total_rows = self.last_visual_row() + 1;
        let visible_rows = self.input_visible_rows();
        self.editor.input_viewport_start = viewport_start_with_cursor(
            self.editor.input_viewport_start,
            cursor_row,
            total_rows,
            visible_rows,
        );
    }

    /// Pushes the current prompt onto input history and resets to a
    /// fresh empty prompt. An empty prompt does not add an entry, but may
    /// still enforce retention while leaving history navigation. Clears the
    /// sticky column via `write_cursor`.
    fn push_current_as_history_entry(
        &mut self,
        history_replacement: Option<&str>,
        enforce_limit: bool,
    ) {
        if self.editor.buffer.is_empty() {
            if enforce_limit {
                self.limit_input_history();
            }
            return;
        }
        let draft = if let Some(safe) = history_replacement {
            self.editor.current_undo.clear();
            self.editor.current_redo.clear();
            PromptDraft::submitted(safe.to_owned())
        } else {
            self.take_submitted_draft()
        };
        self.push_history_entry_and_reset(Some(draft), enforce_limit);
    }

    /// A navigation stash has no submission handler to replace raw history.
    fn stash_current_in_history(&mut self) -> bool {
        let had_text = !self.editor.buffer.is_empty();
        if !had_text
            && !(self.editor.sensitive_prompt_redactor.is_some() && self.editor.modal.copy_blocked)
        {
            self.limit_input_history();
            return false;
        }
        let draft = self.take_submitted_draft();
        let draft = self.editor.history_projection(|| draft);
        self.push_history_entry_and_reset(draft, true);
        had_text
    }

    fn push_history_entry_and_reset(&mut self, draft: Option<PromptDraft>, enforce_limit: bool) {
        if let Some(draft) = draft {
            self.editor.input_history.push(draft);
        }
        if enforce_limit {
            self.limit_input_history();
        }
        self.editor.buffer.clear();
        self.editor.modal.copy_blocked = false;
        self.write_cursor(0);
    }

    fn undo(&mut self) -> bool {
        let Some(snapshot) = self.editor.current_undo.pop() else {
            return false;
        };
        self.editor.current_redo.push(self.current_snapshot());
        self.editor.buffer = snapshot.buffer;
        self.write_cursor(snapshot.cursor.min(self.editor.buffer.len()));
        self.finish_buffer_edit();
        true
    }

    fn redo(&mut self) -> bool {
        let Some(snapshot) = self.editor.current_redo.pop() else {
            return false;
        };
        self.editor.current_undo.push(self.current_snapshot());
        self.editor.buffer = snapshot.buffer;
        self.write_cursor(snapshot.cursor.min(self.editor.buffer.len()));
        self.finish_buffer_edit();
        true
    }

    /// Cycles the completion menu selection by `delta` (+1 forward,
    /// -1 backward) and updates the buffer to preview the new
    /// selection (or restore `original_buffer` when wrapping past the
    /// ends to `selected = None`). Returns `true` if a menu was open.
    fn cycle_completion(&mut self, delta: isize) -> bool {
        let (new_buffer, new_cursor) = {
            let Some(menu) = self.editor.completion.as_mut() else {
                return false;
            };
            let len = menu.candidates.len();
            if len == 0 {
                return false;
            }
            let new_selected = match menu.selected {
                None => Some(if 0 < delta { 0 } else { len - 1 }),
                // Up at the first match drops back to "no preview" so
                // the user sees their original buffer; pressing Up
                // again wraps to the last match.
                Some(0) if delta < 0 => None,
                Some(i) => Some((i as isize + delta).rem_euclid(len as isize) as usize),
            };
            menu.selected = new_selected;
            match new_selected {
                None => (menu.original_buffer.clone(), menu.original_cursor),
                Some(idx) => {
                    let candidate = &menu.candidates[idx];
                    let buf = candidate.replacement.clone();
                    let cursor = candidate.cursor;
                    (buf, cursor)
                }
            }
        };
        self.editor.buffer = new_buffer;
        self.write_cursor(new_cursor);
        self.advance_completion_generation();
        true
    }

    /// Move on the original draft, never implicitly accepting a preview.
    fn restore_preview(&mut self) -> bool {
        self.editor
            .completion
            .as_ref()
            .is_some_and(|menu| menu.selected.is_some())
            && self.dismiss_completion()
    }

    /// Closes the completion menu. If a candidate was previewed,
    /// restores the original buffer; otherwise leaves the buffer
    /// alone. Returns `true` if a menu was open.
    fn dismiss_completion(&mut self) -> bool {
        let Some(menu) = self.editor.completion.take() else {
            return false;
        };
        if menu.selected.is_some() {
            self.editor.buffer = menu.original_buffer;
            self.write_cursor(menu.original_cursor);
        }
        self.advance_completion_generation();
        true
    }

    /// Accepts the currently previewed candidate and closes the menu. An
    /// acceptance-specific replacement supersedes the preview when present.
    /// Returns `true` if a candidate was accepted (i.e. the menu had a
    /// selection).
    fn accept_completion(&mut self) -> bool {
        if self.editor.retired_preview.take().is_some() {
            // The original draft has already been restored. This key was
            // meant to accept a preview, not submit the draft.
            return true;
        }
        let Some(menu) = self.editor.completion.take() else {
            return false;
        };
        let Some(selected) = menu.selected else {
            self.editor.completion = Some(menu);
            return false;
        };
        if let Some(acceptance) = &menu.candidates[selected].acceptance {
            self.editor.buffer.clone_from(&acceptance.replacement);
            self.write_cursor(acceptance.cursor);
        }
        self.advance_completion_generation();
        true
    }

    /// Steps history navigation by `delta`. Enters history-nav mode
    /// from `Editing` when moving backward and history exists. Moving
    /// forward from a non-empty editing buffer stores it as history
    /// and opens a fresh empty prompt. Returns `true` if the buffer
    /// changed.
    ///
    /// Cursor placement preserves the visual column so that
    /// `Up`/`Down` across prompts feels like one continuous text:
    /// stepping back lands on the previous entry's last visual row,
    /// stepping forward lands on the next entry's first visual row,
    /// both at (or clamped to) the column the cursor was on.
    fn step_history(&mut self, delta: isize) -> bool {
        let target_col = self.vertical_target_col();
        if self.editor.history_nav.is_none() {
            if 0 < delta {
                return self.stash_current_in_history();
            }
            return self.enter_history_nav(target_col);
        }
        self.advance_history_nav(delta, target_col)
    }

    /// Switches from `Editing` into history-navigation mode at the
    /// most recent entry, with the cursor placed at the previous
    /// entry's last visual row at `target_col`.
    fn enter_history_nav(&mut self, target_col: usize) -> bool {
        if self.editor.input_history.is_empty() {
            return false;
        }
        let mut nav = self.history_with_wip();
        nav.index -= 1;
        self.load_draft(nav.entries[nav.index].draft.clone());
        let new_cursor = self.cursor_byte_at(self.last_visual_row(), target_col);
        self.write_cursor_keep_sticky(new_cursor);
        self.editor.history_nav = Some(nav);
        true
    }

    fn history_with_wip(&self) -> HistoryNav {
        let mut entries: Vec<_> = self
            .editor
            .input_history
            .iter()
            .cloned()
            .enumerate()
            .map(|(source_index, draft)| HistoryNavEntry {
                draft,
                source_index: Some(source_index),
            })
            .collect();
        entries.push(HistoryNavEntry {
            draft: self.current_draft(),
            source_index: None,
        });
        HistoryNav {
            index: entries.len() - 1,
            entries,
        }
    }

    fn insert_before_current(&mut self, entry: HistoryNavEntry, activate: bool) {
        // Inserting a queued recall can interrupt an unaccepted completion
        // preview. Snapshot the navigation copy without changing its source.
        self.sync_history_slot(false);
        let mut nav = self
            .editor
            .history_nav
            .take()
            .unwrap_or_else(|| self.history_with_wip());
        nav.entries.insert(nav.index, entry);
        if activate {
            self.load_draft(nav.entries[nav.index].draft.clone());
            self.write_cursor(self.editor.buffer.len());
            self.editor.completion = None;
        } else {
            nav.index += 1;
        }
        self.editor.history_nav = Some(nav);
    }

    fn preserve_recalled_prompt(&mut self, text: String) -> Event {
        let limits = self.input_history_limits();
        let draft = PromptDraft::submitted(text);
        if draft.buffer.len() > limits.max_bytes || limits.max_entries == 0 {
            self.insert_before_current(
                HistoryNavEntry {
                    draft,
                    source_index: None,
                },
                false,
            );
            return Event::Notice("Recalled prompt exceeded history size limit; press Up before submitting to retrieve.".into());
        }
        let index = self.editor.input_history.len();
        self.editor.input_history.push(draft.clone());
        self.editor.last_submitted_input_retained = false;
        self.editor.last_submitted_recalled_source = None;
        if self.editor.history_nav.is_some() {
            // Active navigation owns indices until it exits and trims history.
            self.insert_before_current(
                HistoryNavEntry {
                    draft,
                    source_index: Some(index),
                },
                false,
            );
        } else {
            self.limit_input_history();
        }
        Event::Notice("Recalled prompt saved to input history; press Up to retrieve.".into())
    }

    /// Steps within an already-active history navigation. Going past
    /// the WIP slot (Down at the latest entry) pushes the WIP buffer
    /// onto history and returns to a fresh prompt, mirroring Down
    /// from `Editing`.
    fn advance_history_nav(&mut self, delta: isize, target_col: usize) -> bool {
        let nav = self
            .editor
            .history_nav
            .as_ref()
            .expect("caller checked Some");
        let new_index = nav.index as isize + delta;
        if new_index < 0 {
            return false;
        }
        if new_index >= nav.entries.len() as isize {
            let wip = nav.entries.last().map(|entry| entry.draft.clone());
            self.editor.history_nav = None;
            if let Some(wip) = wip {
                self.load_draft(wip);
            }
            return self.stash_current_in_history();
        }
        self.sync_history_slot(true);
        let nav = self.editor.history_nav.as_mut().expect("active history");
        nav.index = new_index as usize;
        let new_draft = nav.entries[nav.index].draft.clone();
        self.load_draft(new_draft);
        let target_row = if delta < 0 { self.last_visual_row() } else { 0 };
        let new_cursor = self.cursor_byte_at(target_row, target_col);
        self.write_cursor_keep_sticky(new_cursor);
        true
    }
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
enum KeyBinding {
    Ctrl(char),
    CtrlShift(char),
    Meta(char),
    CtrlKey(KeyCode),
    Key(KeyCode),
}

fn parse_plain_key_code(input: &str) -> Option<KeyCode> {
    match input.to_ascii_lowercase().as_str() {
        "backspace" => Some(KeyCode::Backspace),
        "backtab" | "shift-tab" => Some(KeyCode::BackTab),
        "delete" | "del" => Some(KeyCode::Delete),
        "down" => Some(KeyCode::Down),
        "end" => Some(KeyCode::End),
        "enter" => Some(KeyCode::Enter),
        "esc" | "escape" => Some(KeyCode::Esc),
        "home" => Some(KeyCode::Home),
        "left" => Some(KeyCode::Left),
        "right" => Some(KeyCode::Right),
        "tab" => Some(KeyCode::Tab),
        "up" => Some(KeyCode::Up),
        _ => None,
    }
}

fn parse_key_binding(input: &str) -> Option<KeyBinding> {
    let input = input.trim_matches('`');
    if let Some(code) = parse_plain_key_code(input) {
        return Some(KeyBinding::Key(code));
    }
    if let Some(rest) = input.strip_prefix("M-") {
        let mut chars = rest.chars();
        let ch = chars.next()?;
        return (chars.next().is_none() && ch.is_ascii()).then_some(KeyBinding::Meta(ch));
    }
    let rest = input
        .strip_prefix("C-")
        .or_else(|| input.strip_prefix("c-"))?;
    match rest.to_ascii_lowercase().as_str() {
        "enter" => return Some(KeyBinding::CtrlKey(KeyCode::Enter)),
        "up" => return Some(KeyBinding::CtrlKey(KeyCode::Up)),
        "down" => return Some(KeyBinding::CtrlKey(KeyCode::Down)),
        _ => {}
    }
    let mut chars = rest.chars();
    let ch = chars.next()?;
    if chars.next().is_some() {
        return None;
    }
    if ch.is_ascii_uppercase() {
        Some(KeyBinding::CtrlShift(ch.to_ascii_lowercase()))
    } else {
        Some(KeyBinding::Ctrl(ch.to_ascii_lowercase()))
    }
}

fn key_binding_for_event(key: KeyEvent, ctrl: bool) -> Option<KeyBinding> {
    let modifiers = key.modifiers;
    let plain = modifiers.is_empty();
    let ctrl_only = modifiers == KeyModifiers::CONTROL;

    match key.code {
        KeyCode::Char(ch) if modifiers == KeyModifiers::ALT => Some(KeyBinding::Meta(ch)),
        KeyCode::Char(ch)
            if ctrl
                && ch.is_ascii_alphabetic()
                && (modifiers.contains(KeyModifiers::SHIFT) || ch.is_ascii_uppercase()) =>
        {
            Some(KeyBinding::CtrlShift(ch.to_ascii_lowercase()))
        }
        KeyCode::Char(ch) if ctrl => Some(KeyBinding::Ctrl(ch.to_ascii_lowercase())),
        KeyCode::Char(ch @ '\u{1}'..='\u{1a}') => {
            let letter = (b'a' + ch as u8 - 1) as char;
            Some(KeyBinding::Ctrl(letter))
        }
        KeyCode::Enter if ctrl_only => Some(KeyBinding::CtrlKey(KeyCode::Enter)),
        KeyCode::Up | KeyCode::Down if ctrl_only => Some(KeyBinding::CtrlKey(key.code)),
        KeyCode::BackTab => Some(KeyBinding::Key(KeyCode::BackTab)),
        KeyCode::Backspace
        | KeyCode::Delete
        | KeyCode::Down
        | KeyCode::End
        | KeyCode::Enter
        | KeyCode::Esc
        | KeyCode::Home
        | KeyCode::Left
        | KeyCode::Right
        | KeyCode::Tab
        | KeyCode::Up
            if plain =>
        {
            Some(KeyBinding::Key(key.code))
        }
        _ => None,
    }
}
/// High-level events surfaced to the downstream event loop.
pub enum Event {
    /// Upload opaque native originals without exposing bodies to drafts.
    PasteBlobsUpload {
        /// Exact local upload attempt identity.
        id: u64,
        /// Complete validated bundle retained for explicit retry.
        content: PasteContent,
    },
    /// Upload complete PNG bytes without inserting binary content in the draft.
    PastePngUpload {
        /// Exact local upload attempt identity.
        id: u64,
        /// Source retained outside prompt/history presentation.
        bytes: Arc<[u8]>,
    },
    /// Upload normalized text without exposing it to the editable draft.
    PasteUpload {
        /// Exact local attempt identity, never a wire or session authority.
        id: u64,
        /// Normalized source retained outside prompt/history presentation.
        text: Arc<str>,
    },
    /// Discard the pending paste; the original draft remains unchanged.
    PasteCancelled {
        /// Attempt whose late completion must no longer edit the draft.
        id: u64,
    },
    /// The user queued or submitted a line without a selected completion
    /// preview.
    Line(String, PromptSubmission),
    /// The user signalled EOF (Ctrl-D on empty line).
    Eof,
    /// The user requested prompt cancellation with a second consecutive Ctrl-C.
    CancelPrompt,
    /// The terminal was resized.
    Resize { width: u16, height: u16 },
    /// The terminal reported focus gained or lost.
    FocusChanged { focused: bool },
    /// The input buffer or completion menu state changed. Fires for
    /// keystrokes that mutate the buffer and for completion menu
    /// open/close/cycle. Caller should re-render anything that
    /// depends on either (typically the menu and the prompt itself).
    BufferChanged,
    /// A background owner requested that the completion menu be recomputed
    /// without changing the prompt buffer.
    CompletionRefresh,
    /// The user pressed Ctrl-Enter with a candidate previewed in the
    /// menu. The buffer is now the candidate's accepted replacement and
    /// completion has been re-evaluated for that buffer. The caller
    /// should re-render the menu area but typically *should not*
    /// submit — a second Ctrl-Enter is expected to confirm.
    CompletionAccept,
    /// The user pressed Shift-Tab outside an open completion menu.
    /// Inside a menu it cycles backwards and is consumed internally.
    BackTab,
    /// The user pressed Escape outside an open completion menu.
    Escape,
    /// The user activated a configured key binding.
    Binding(String),
    /// A local prompt notice should be printed above the prompt.
    Notice(String),
    /// The user requested an external editor (Ctrl-O / Ctrl-G).
    /// Caller is expected to call [`Term::pause_for_external`], spawn
    /// `$VISUAL`/`$EDITOR`, and call [`Term::resume_after_external`].
    ExternalEditor,
}

/// User-selected permission for a prompt to activate its recipient.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PromptSubmission {
    /// Accept input without independently interrupting existing work.
    Queue,
    /// Make input immediately ready at the next legal scheduling cut.
    Submit,
}

/// References removed from one ordered render zone.
#[derive(Default)]
struct ZoneRemoval {
    /// Number of removed references.
    count: usize,
    /// First entry whose removal changes the remaining suffix.
    first_index: Option<usize>,
}

/// Removes every occurrence of `id` from one rendered zone.
fn remove_all_from_zone(zone: &mut Vec<BlockId>, id: BlockId) -> ZoneRemoval {
    let mut removal = ZoneRemoval::default();
    let mut index = 0;
    zone.retain(|&candidate| {
        let current_index = index;
        index += 1;
        if candidate == id {
            removal.count += 1;
            removal.first_index.get_or_insert(current_index);
            false
        } else {
            true
        }
    });
    removal
}

/// Snapshot of terminal output zones, excluding prompt input/history state.
#[derive(Clone, Debug, Default)]
pub struct OutputSnapshot {
    blocks: HashMap<BlockId, OutputBlock>,
    block_debug_ids: HashMap<BlockId, String>,
    /// Next block identity allocated within this presentation model.
    next_id: u64,
    history: Vec<BlockId>,
    above_active: Vec<BlockId>,
    above_sticky: Vec<BlockId>,
    suggestions: Vec<BlockId>,
    below: Vec<BlockId>,
}

impl OutputSnapshot {
    /// Returns the number of blocks retained by this presentation model.
    pub fn block_count(&self) -> usize {
        self.blocks.len()
    }

    /// Returns the ordered block ids currently present in the suggestions zone.
    pub fn suggestion_ids(&self) -> &[BlockId] {
        &self.suggestions
    }

    /// Allocates and stores a block in this output snapshot.
    pub fn new_block(
        &mut self,
        debug_id: impl Into<String>,
        block: impl Into<StyledBlock>,
    ) -> BlockId {
        self.insert_block(debug_id.into(), OutputBlock::from(block))
    }

    fn insert_block(&mut self, debug_id: String, block: OutputBlock) -> BlockId {
        let id = BlockId(self.next_id);
        self.next_id = self.next_id.saturating_add(1);
        self.blocks.insert(id, block);
        self.block_debug_ids.insert(id, debug_id);
        id
    }

    /// Replaces one block in this output snapshot.
    pub fn set_block(&mut self, id: BlockId, block: impl Into<StyledBlock>) {
        self.blocks.insert(id, OutputBlock::from(block));
        self.block_debug_ids
            .entry(id)
            .or_insert_with(|| format!("set-block-{}", id.0));
    }

    /// Removes one block and all of its zone references.
    pub fn remove_block(&mut self, id: BlockId) {
        self.blocks.remove(&id);
        self.block_debug_ids.remove(&id);
        remove_all_from_zone(&mut self.history, id);
        remove_all_from_zone(&mut self.above_active, id);
        remove_all_from_zone(&mut self.above_sticky, id);
        remove_all_from_zone(&mut self.suggestions, id);
        remove_all_from_zone(&mut self.below, id);
    }

    /// Appends a block to snapshot history.
    pub fn push_history(&mut self, id: BlockId) {
        self.history.push(id);
    }

    /// Appends a block to the snapshot active zone.
    pub fn push_above_active(&mut self, id: BlockId) {
        if !self.above_active.contains(&id) {
            self.above_active.push(id);
        }
    }

    /// Moves a block before the first matching snapshot active-zone anchor.
    pub fn push_above_active_before_any<I>(&mut self, id: BlockId, anchors: I)
    where
        I: IntoIterator<Item = BlockId>,
    {
        let anchors = anchors.into_iter().collect::<HashSet<_>>();
        self.above_active.retain(|active_id| *active_id != id);
        let insert_at = self
            .above_active
            .iter()
            .position(|active_id| anchors.contains(active_id))
            .unwrap_or(self.above_active.len());
        self.above_active.insert(insert_at, id);
    }

    /// Appends a block to the snapshot sticky zone.
    pub fn push_above_sticky(&mut self, id: BlockId) {
        if !self.above_sticky.contains(&id) {
            self.above_sticky.push(id);
        }
    }

    /// Removes a block reference from the snapshot sticky zone.
    pub fn remove_above_sticky(&mut self, id: BlockId) {
        self.above_sticky.retain(|block_id| *block_id != id);
    }

    /// Appends a block to the snapshot below-prompt zone.
    pub fn push_below(&mut self, id: BlockId) {
        if !self.below.contains(&id) {
            self.below.push(id);
        }
    }

    /// Creates and appends one snapshot history block.
    pub fn print_output(
        &mut self,
        debug_id: impl Into<String>,
        block: impl Into<OutputBlock>,
    ) -> BlockId {
        let id = self.insert_block(debug_id.into(), block.into());
        self.push_history(id);
        id
    }
}

/// A cloneable handle for mutating prompt zones from any thread.
///
/// Setters update the shared state but do **not** trigger a redraw.
/// Call [`redraw`](TermHandle::redraw) after making all changes.
#[derive(Clone)]
pub struct TermHandle {
    state: Arc<Mutex<SharedState>>,
    output_transaction: Arc<Mutex<()>>,
    sync_condvar: Arc<std::sync::Condvar>,
    redraw: tau_blocking_notify_channel::Sender,
    input_tx: path_std_sync::mpsc::Sender<InputMessage>,
    /// Number of transcript-sized output snapshot clones requested.
    output_snapshot_count: Arc<path_std_sync::atomic::AtomicU64>,
    /// Number of transcript-sized output snapshots transferred by ownership.
    output_snapshot_take_count: Arc<path_std_sync::atomic::AtomicU64>,
    /// Number of asynchronous redraw notifications released by this handle.
    #[cfg(feature = "redraw-test-counter")]
    redraw_request_count: Arc<path_std_sync::atomic::AtomicU64>,
    /// Number of retired styled-block owners observed after lock release.
    #[cfg(test)]
    retirement_probe_count: Arc<path_std_sync_atomic::AtomicU64>,
}

thread_local! {
    static HELD_OUTPUT_TRANSACTIONS: RefCell<HashMap<usize, usize>> = RefCell::new(HashMap::new());
    #[cfg(test)]
    static HELD_SHARED_STATES: RefCell<HashMap<usize, usize>> = RefCell::new(HashMap::new());
    static RETIRED_STYLED_BLOCKS: RefCell<HashMap<usize, Vec<RetiredStyledBlocks>>> =
        RefCell::new(HashMap::new());
}

/// Shared terminal state guard with thread-local lock-state tracking.
#[cfg(test)]
struct SharedStateGuard<'a> {
    /// Underlying shared-state mutex guard.
    guard: MutexGuard<'a, SharedState>,
    /// Process-local identity of the shared state mutex.
    key: usize,
}

#[cfg(test)]
impl std::ops::Deref for SharedStateGuard<'_> {
    type Target = SharedState;

    fn deref(&self) -> &Self::Target {
        &self.guard
    }
}

#[cfg(test)]
impl std::ops::DerefMut for SharedStateGuard<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.guard
    }
}

#[cfg(test)]
impl Drop for SharedStateGuard<'_> {
    fn drop(&mut self) {
        HELD_SHARED_STATES.with(|held| {
            let mut held = held.borrow_mut();
            let depth = held
                .get_mut(&self.key)
                .expect("shared terminal state lock depth missing");
            *depth -= 1;
            if *depth == 0 {
                held.remove(&self.key);
            }
        });
    }
}

/// Shared terminal state guard without test-only lock-state tracking.
#[cfg(not(test))]
type SharedStateGuard<'a> = MutexGuard<'a, SharedState>;

struct OutputTransactionDepthGuard {
    key: usize,
}

impl Drop for OutputTransactionDepthGuard {
    fn drop(&mut self) {
        HELD_OUTPUT_TRANSACTIONS.with(|held| {
            let mut held = held.borrow_mut();
            let depth = held
                .get_mut(&self.key)
                .expect("output transaction depth missing");
            *depth -= 1;
            if *depth == 0 {
                held.remove(&self.key);
            }
        });
    }
}

/// Guard that serializes terminal output snapshot mutations.
struct OutputTransactionGuard<'a> {
    guard: Option<MutexGuard<'a, ()>>,
    depth: Option<OutputTransactionDepthGuard>,
    key: usize,
    /// Monotonic acquisition time used for content-free hold diagnostics.
    acquired_at: std::time::Instant,
    #[cfg(test)]
    state: Arc<Mutex<SharedState>>,
    #[cfg(test)]
    retirement_probe_count: Arc<path_std_sync_atomic::AtomicU64>,
}

/// Styled blocks removed from the shared terminal presentation.
enum RetiredStyledBlocks {
    /// One replaced or explicitly removed block.
    One(OutputBlock),
    /// Every block displaced by an output snapshot replacement.
    Snapshot(HashMap<BlockId, OutputBlock>),
}

impl Drop for OutputTransactionGuard<'_> {
    fn drop(&mut self) {
        let held = self.acquired_at.elapsed();
        if Duration::from_millis(500) <= held && admit_stall_warning() {
            tracing::warn!(
                target: "tau_cli_term_raw::frontend_progress",
                hold_ms = held.as_millis(),
                "terminal output transaction stalled"
            );
        }

        let retired = RETIRED_STYLED_BLOCKS
            .with(|retired| retired.borrow_mut().remove(&self.key).unwrap_or_default());
        drop(self.depth.take());
        drop(self.guard.take());

        for retired in retired {
            #[cfg(test)]
            {
                assert!(
                    !HELD_OUTPUT_TRANSACTIONS.with(|held| held.borrow().contains_key(&self.key)),
                    "styled block retirement must follow output transaction release"
                );
                assert!(
                    !HELD_SHARED_STATES.with(|held| {
                        held.borrow()
                            .contains_key(&(Arc::as_ptr(&self.state) as usize))
                    }),
                    "styled block retirement must follow shared terminal state release"
                );
                self.retirement_probe_count
                    .fetch_add(1, path_std_sync_atomic::Ordering::Relaxed);
            }
            match retired {
                RetiredStyledBlocks::One(block) => drop(block),
                RetiredStyledBlocks::Snapshot(blocks) => drop(blocks),
            }
        }
    }
}

/// Owned redraw-suppression scope that may span multiple renderer calls.
///
/// Dropping the guard releases one nesting level and emits at most one
/// coalesced redraw notification for all mutations made while it was held.
#[must_use = "redraw suppression ends immediately when the guard is dropped"]
pub struct RedrawSuppressionGuard {
    handle: TermHandle,
}

impl RedrawSuppressionGuard {
    fn new(handle: &TermHandle) -> Self {
        {
            let mut st = handle.lock();
            st.terminal.redraw_suppression = st.terminal.redraw_suppression.saturating_add(1);
        }
        Self {
            handle: handle.clone(),
        }
    }
}

impl Drop for RedrawSuppressionGuard {
    fn drop(&mut self) {
        let notify = {
            let mut st = self.handle.lock();
            st.terminal.redraw_suppression = st.terminal.redraw_suppression.saturating_sub(1);
            if st.terminal.redraw_suppression == 0 && st.terminal.redraw_dirty_while_suppressed {
                st.terminal.redraw_dirty_while_suppressed = false;
                true
            } else {
                false
            }
        };
        if notify {
            self.handle.release_redraw_notification();
        }
    }
}

impl TermHandle {
    fn lock(&self) -> SharedStateGuard<'_> {
        let guard = self.state.lock().expect("term state mutex poisoned");
        #[cfg(test)]
        {
            let key = Arc::as_ptr(&self.state) as usize;
            HELD_SHARED_STATES.with(|held| {
                *held.borrow_mut().entry(key).or_insert(0) += 1;
            });
            SharedStateGuard { guard, key }
        }
        #[cfg(not(test))]
        {
            guard
        }
    }

    fn output_transaction_key(&self) -> usize {
        Arc::as_ptr(&self.output_transaction) as usize
    }

    fn output_transaction_is_held(&self) -> bool {
        let key = self.output_transaction_key();
        HELD_OUTPUT_TRANSACTIONS.with(|held| held.borrow().contains_key(&key))
    }

    fn mark_output_transaction_held(&self) -> OutputTransactionDepthGuard {
        let key = self.output_transaction_key();
        HELD_OUTPUT_TRANSACTIONS.with(|held| {
            let mut held = held.borrow_mut();
            *held.entry(key).or_insert(0) += 1;
        });
        OutputTransactionDepthGuard { key }
    }

    /// Retains removed styled blocks until the outer output transaction
    /// unlocks.
    fn retire_styled_blocks(&self, retired: RetiredStyledBlocks) {
        let key = self.output_transaction_key();
        // ast-grep-ignore: debug-assert-expression-must-not-mutate
        debug_assert!(self.output_transaction_is_held());
        RETIRED_STYLED_BLOCKS.with(|retirements| {
            retirements
                .borrow_mut()
                .entry(key)
                .or_default()
                .push(retired);
        });
    }

    /// Returns how many styled-block owners reached the post-lock drop probe.
    #[cfg(test)]
    fn retirement_probe_count(&self) -> u64 {
        self.retirement_probe_count
            .load(path_std_sync_atomic::Ordering::Relaxed)
    }

    fn output_transaction_barrier(&self) -> Option<OutputTransactionGuard<'_>> {
        if self.output_transaction_is_held() {
            return None;
        }
        let waiting_at = path_std_time::Instant::now();
        tracing::trace!(
            target: "tau_cli_term_raw::frontend_progress",
            "terminal output transaction acquisition started"
        );
        let guard = self
            .output_transaction
            .lock()
            .expect("term output transaction mutex poisoned");
        let waited = waiting_at.elapsed();
        tracing::trace!(
            target: "tau_cli_term_raw::frontend_progress",
            wait_us = waited.as_micros(),
            "terminal output transaction acquired"
        );
        if Duration::from_millis(500) <= waited && admit_stall_warning() {
            tracing::warn!(
                target: "tau_cli_term_raw::frontend_progress",
                wait_ms = waited.as_millis(),
                "terminal output transaction acquisition stalled"
            );
        }
        let depth = self.mark_output_transaction_held();
        Some(OutputTransactionGuard {
            guard: Some(guard),
            depth: Some(depth),
            key: self.output_transaction_key(),
            acquired_at: path_std_time::Instant::now(),
            #[cfg(test)]
            state: Arc::clone(&self.state),
            #[cfg(test)]
            retirement_probe_count: Arc::clone(&self.retirement_probe_count),
        })
    }

    fn request_redraw_locked(st: &mut SharedState) -> bool {
        if st.terminal.redraw_suppression == 0 {
            true
        } else {
            st.terminal.redraw_dirty_while_suppressed = true;
            false
        }
    }

    fn notify_redraw(&self) {
        let notify = {
            let mut st = self.lock();
            Self::request_redraw_locked(&mut st)
        };
        if notify {
            self.release_redraw_notification();
        }
    }

    /// Releases one asynchronous redraw notification and records it in tests.
    fn release_redraw_notification(&self) {
        #[cfg(feature = "redraw-test-counter")]
        self.redraw_request_count
            .fetch_add(1, path_std_sync_atomic::Ordering::Relaxed);
        self.redraw.notify();
    }

    /// Requests that the prompt input loop stop and return EOF.
    ///
    /// The input loop waits on an internal channel rather than polling, so a
    /// shutdown message is sent after the shared flag is set to wake any
    /// blocked receiver immediately. Blocking crossterm reads that are
    /// already in flight may finish later; their events are ignored after
    /// this flag is set.
    pub fn request_input_shutdown(&self) {
        {
            let mut st = self.lock();
            st.terminal.input_shutdown = true;
            st.terminal.stop_clipboard_export();
        }
        let _ = self.input_tx.send(InputMessage::Shutdown);
    }

    /// Whether prompt edits may offer candidates or invoke completion commands.
    pub fn prompt_completions_enabled(&self) -> bool {
        self.lock().editor.completions_enabled()
    }

    /// Requests a completion-source refresh without changing the prompt buffer.
    ///
    /// The input owner recomputes the menu and redraws it, so background state
    /// updates never run completion code on their own threads.
    pub fn request_completion_refresh(&self) {
        let _ = self.input_tx.send(InputMessage::RefreshCompletion);
    }

    /// Returns the generation that a background completion owner must preserve
    /// before requesting a guarded menu refresh.
    pub fn completion_refresh_generation(&self) -> u64 {
        self.lock().editor.completion_generation
    }

    /// Retire a source lookup synchronously, even if its menu has since
    /// been previewed. Only the input owner may recompute candidates.
    pub fn retire_completion(&self, generation: u64) {
        let mut st = self.lock();
        // A refresh may already own the current generation while an
        // older menu is still visible (e.g. after a boundary key).
        let menu = st.editor.completion.as_ref();
        if st.editor.completion_generation != generation
            && !menu.is_some_and(|menu| menu.source_generation == generation)
        {
            return;
        }
        let preview = menu.is_some_and(|menu| menu.selected.is_some());
        let awaiting_key = st.editor.retired_preview == Some(st.editor.completion_generation);
        if !st.dismiss_completion() {
            st.advance_completion_generation();
        }
        let generation = st.editor.completion_generation;
        if preview || awaiting_key {
            st.editor.retired_preview = Some(generation);
        }
        drop(st);
        let _ = self
            .input_tx
            .send(InputMessage::Raw(RawEvent::CompletionRetired {
                generation,
                preview,
            }));
    }

    /// Requests a completion refresh only if the input interaction still
    /// matches `generation` and no candidate is currently previewed.
    pub fn request_completion_refresh_if_generation(&self, generation: u64) {
        let _ = self
            .input_tx
            .send(InputMessage::RefreshCompletionIfGeneration(generation));
    }

    /// Run `f` while redraw notifications from this handle are suppressed.
    ///
    /// Mutations remain visible in shared state, but redraw requests are marked
    /// dirty and coalesced into one notification after the outermost nested
    /// suppression scope exits. Use this to publish related visible-state
    /// changes as one coherent rendered frame.
    pub fn with_redraw_suppressed<R>(&self, f: impl FnOnce() -> R) -> R {
        let _guard = RedrawSuppressionGuard::new(self);
        f()
    }

    /// Suppress redraw notifications until the returned owned guard is dropped.
    ///
    /// Prefer [`Self::with_redraw_suppressed`] for one lexical operation. This
    /// owned form exists for bounded multi-message publication such as initial
    /// attachment catch-up.
    pub fn suppress_redraws(&self) -> RedrawSuppressionGuard {
        RedrawSuppressionGuard::new(self)
    }

    /// Run `f` while terminal output snapshot mutations from other threads are
    /// blocked.
    ///
    /// This transaction is intentionally narrower than the shared
    /// terminal-state mutex: callers can perform a multi-step snapshot swap
    /// using ordinary [`TermHandle`] methods without exposing the temporary
    /// snapshot to local output producers that own only a cloned handle.
    pub fn with_output_transaction<R>(&self, f: impl FnOnce() -> R) -> R {
        let _transaction = self.output_transaction_barrier();
        f()
    }

    /// Triggers a redraw of the terminal.
    ///
    /// Call this after updating one or more blocks/zones. Multiple
    /// calls coalesce into a single repaint.
    ///
    /// This goes through the differential update path — only the
    /// visible viewport is repainted. Use it for any mutation
    /// guaranteed to be inside the viewport (input, status chip,
    /// streaming live blocks, newly-printed blocks). For mutations
    /// to past blocks that may have scrolled into scrollback, use
    /// [`invalidate_screen`](Self::invalidate_screen) instead. See
    /// `README.md` § "When mutations need a full redraw" for the
    /// full rule.
    pub fn redraw(&self) {
        self.notify_redraw();
    }

    /// Registers one completed selected-transcript mutation for flush
    /// correlation.
    ///
    /// The caller must establish raw frontend-progress TRACE interest before
    /// calling. The delivery identity and caller-owned opaque label remain
    /// process-local and content-free. A caller whose typed opaque fact
    /// invalidates a visible predecessor must suppress redraw
    /// capture across both its presentation mutation and this registration.
    /// Returns `true` exactly when redraw capture was suppressed while the
    /// registration held shared terminal state; `false` means capture was not
    /// suppressed. The return value does not report notification delivery or
    /// eventual writer success.
    pub fn observe_presentation_mutation(
        &self,
        delivery_id: RendererDeliveryId,
        fact: OpaquePresentationFact,
    ) -> bool {
        self.observe_presentation_mutation_enabled(delivery_id, fact)
    }

    /// Registers a fact after the caller has established trace interest.
    fn observe_presentation_mutation_enabled(
        &self,
        delivery_id: RendererDeliveryId,
        fact: OpaquePresentationFact,
    ) -> bool {
        let observed_at = path_std_time::Instant::now();
        let (notify, capture_suppressed) = {
            let mut st = self.lock();
            st.presentation_observations
                .register(delivery_id, fact, observed_at);
            (
                Self::request_redraw_locked(&mut st),
                st.terminal.redraw_suppression != 0,
            )
        };
        if notify {
            self.release_redraw_notification();
        }
        capture_suppressed
    }

    /// Registers a presentation fact without requiring a global test
    /// subscriber.
    #[cfg(test)]
    fn observe_presentation_mutation_for_test(
        &self,
        delivery_id: RendererDeliveryId,
        fact: OpaquePresentationFact,
    ) -> bool {
        self.observe_presentation_mutation_enabled(delivery_id, fact)
    }

    /// Returns how many asynchronous redraw notifications this handle released.
    ///
    /// This excludes synchronous redraw barriers, which directly notify the
    /// renderer so callers can wait for their completion.
    #[cfg(feature = "redraw-test-counter")]
    pub fn redraw_request_count(&self) -> u64 {
        self.redraw_request_count
            .load(path_std_sync_atomic::Ordering::Relaxed)
    }

    /// Drops every rendered block from every output zone and forces a
    /// full repaint. The prompt, current input buffer, and input-line
    /// history are left intact.
    pub fn clear_output(&self) {
        self.replace_output_snapshot(OutputSnapshot::default());
    }

    /// Returns a clone of all output blocks/zones, excluding prompt input and
    /// prompt-history state.
    pub fn output_snapshot(&self) -> OutputSnapshot {
        self.output_snapshot_count
            .fetch_add(1, path_std_sync_atomic::Ordering::Relaxed);
        let _transaction = self.output_transaction_barrier();
        let st = self.lock();
        OutputSnapshot {
            blocks: st.layout.blocks.clone(),
            block_debug_ids: st.layout.block_debug_ids.clone(),
            next_id: st.layout.next_id,
            history: st.layout.history.clone(),
            above_active: st.layout.above_active.clone(),
            above_sticky: st.layout.above_sticky.clone(),
            suggestions: st.layout.suggestions.clone(),
            below: st.layout.below.clone(),
        }
    }

    /// Returns how many full terminal output snapshots this handle has cloned.
    ///
    /// This content-free counter supports frontend progress diagnostics and
    /// guards hidden-agent rendering against transcript-sized clone
    /// regressions.
    pub fn output_snapshot_count(&self) -> u64 {
        self.output_snapshot_count
            .load(path_std_sync_atomic::Ordering::Relaxed)
    }

    /// Transfers all output blocks and zones out of the visible terminal.
    ///
    /// The returned snapshot owns the exact map and zone allocations formerly
    /// installed in the terminal. Prompt input and prompt history remain in the
    /// terminal. Callers must install another snapshot before allowing visible
    /// output mutations.
    pub fn take_output_snapshot(&self) -> OutputSnapshot {
        self.output_snapshot_take_count
            .fetch_add(1, path_std_sync_atomic::Ordering::Relaxed);
        let _transaction = self.output_transaction_barrier();
        let mut st = self.lock();
        let snapshot = OutputSnapshot {
            blocks: std::mem::take(&mut st.layout.blocks),
            block_debug_ids: std::mem::take(&mut st.layout.block_debug_ids),
            next_id: st.layout.next_id,
            history: std::mem::take(&mut st.layout.history),
            above_active: std::mem::take(&mut st.layout.above_active),
            above_sticky: std::mem::take(&mut st.layout.above_sticky),
            suggestions: std::mem::take(&mut st.layout.suggestions),
            below: std::mem::take(&mut st.layout.below),
        };
        st.rebuild_history_refs();
        snapshot
    }

    /// Returns how many output snapshots this handle has transferred by
    /// ownership rather than cloned.
    ///
    /// This content-free counter distinguishes selection handoffs from
    /// transcript-sized clone requests in frontend progress diagnostics.
    pub fn output_snapshot_take_count(&self) -> u64 {
        self.output_snapshot_take_count
            .load(path_std_sync_atomic::Ordering::Relaxed)
    }

    /// Replaces all output blocks/zones, preserving prompt input and history.
    pub fn replace_output_snapshot(&self, snapshot: OutputSnapshot) {
        self.replace_output_snapshot_inner(snapshot, true, true);
    }

    /// Replaces all output blocks/zones without invalidating or redrawing.
    /// The caller must ensure the visible terminal still corresponds to the
    /// restored snapshot.
    pub fn replace_output_snapshot_quiet(&self, snapshot: OutputSnapshot) {
        self.replace_output_snapshot_inner(snapshot, false, false);
    }

    fn replace_output_snapshot_inner(
        &self,
        snapshot: OutputSnapshot,
        invalidate_screen: bool,
        notify: bool,
    ) {
        let _transaction = self.output_transaction_barrier();
        let mut st = self.lock();
        let retired_blocks = std::mem::replace(&mut st.layout.blocks, snapshot.blocks);
        st.layout.block_debug_ids = snapshot.block_debug_ids;
        st.layout.next_id = st.layout.next_id.max(snapshot.next_id);
        st.layout.history = snapshot.history;
        st.rebuild_history_refs();
        st.layout.above_active = snapshot.above_active;
        st.layout.above_sticky = snapshot.above_sticky;
        st.layout.suggestions = snapshot.suggestions;
        st.layout.below = snapshot.below;
        if invalidate_screen {
            // The next frame belongs to the replacement, not to uncaptured
            // mutations of the outgoing transcript.
            st.presentation_observations.discard_pending();
            st.terminal.invalidate_screen = true;
        }
        let notify = notify && Self::request_redraw_locked(&mut st);
        drop(st);
        if !retired_blocks.is_empty() {
            self.retire_styled_blocks(RetiredStyledBlocks::Snapshot(retired_blocks));
        }
        if notify {
            self.release_redraw_notification();
        }
    }

    /// Forces the next redraw to take the full-render path: clear
    /// the visible screen + scrollback (`\x1b[2J\x1b[H\x1b[3J`)
    /// and re-emit the configured suffix of rendered history/log rows plus the
    /// fixed tail. Overflow naturally rebuilds recent terminal scrollback, but
    /// full-redraw plans intentionally omit rubber.
    ///
    /// Use this when a mutation affects rows that may already be in
    /// terminal scrollback — e.g. toggling visibility of a block from
    /// a past turn (`:set show-diff`, `:set show-thinking`). The
    /// differential renderer only repaints the visible window, so
    /// without invalidation those scrolled-out rows would remain as
    /// stale fossils that disagree with current state. See
    /// `README.md` § "When mutations need a full redraw".
    pub fn invalidate_screen(&self) {
        let _transaction = self.output_transaction_barrier();
        self.lock().terminal.invalidate_screen = true;
        self.notify_redraw();
    }

    /// Current terminal size tracked by the renderer.
    pub fn size(&self) -> (usize, usize) {
        let st = self.lock();
        (st.terminal.width, st.terminal.height)
    }

    /// Current terminal height tracked by the renderer.
    pub fn height(&self) -> usize {
        self.lock().terminal.height
    }

    /// Number of full renders performed by the redraw thread since
    /// terminal creation. Temporary debugging aid for scrollback bugs.
    pub fn full_render_count(&self) -> u64 {
        self.lock().terminal.full_render_count
    }

    /// Maximum number of rendered history/log rows replayed during a full
    /// redraw. `usize::MAX` preserves the historical unbounded behavior.
    pub fn redraw_history_size(&self) -> usize {
        self.lock().terminal.redraw_history_size
    }

    /// Updates the maximum number of rendered history/log rows replayed during
    /// full redraw. This method only stores the value; callers decide whether
    /// to invalidate the screen immediately.
    pub fn set_redraw_history_size(&self, redraw_history_size: usize) {
        self.lock().terminal.redraw_history_size = redraw_history_size;
    }

    /// Triggers a redraw and blocks until the redraw thread has
    /// processed it. Uses a generation counter: the caller bumps
    /// `sync_requested`, the redraw thread sets `sync_completed`
    /// atomically with going idle (right before blocking on recv).
    ///
    /// Once shutdown starts or terminal output fails, this returns immediately
    /// without requesting a new redraw. Previously admitted requests still
    /// wait for the redraw owner's final completion.
    pub fn redraw_sync(&self) {
        let mut st = self.lock();
        if st.terminal.shutdown || st.terminal.output_failure.is_some() {
            return;
        }
        st.terminal.sync_requested.advance();
        let target = st.terminal.sync_requested;
        drop(st);

        self.redraw.notify();

        let st = self.state.lock().expect("term state mutex poisoned");
        let _st = self
            .sync_condvar
            .wait_while(st, |s| s.terminal.sync_completed < target)
            .expect("term state mutex poisoned");
    }

    // --- Block management ---

    /// Allocates a new [`BlockId`] and stores the block.
    pub fn new_block(&self, debug_id: impl Into<String>, block: impl Into<StyledBlock>) -> BlockId {
        let _transaction = self.output_transaction_barrier();
        let mut st = self.lock();
        let id = st.alloc_id();
        let debug_id = debug_id.into();
        let block = OutputBlock::from(block);
        let content_empty = block.is_empty();
        let retired_block = st.layout.blocks.insert(id, block);
        st.layout.block_debug_ids.insert(id, debug_id.clone());
        tracing::trace!(target: "tau_cli_term_raw::blocks", ?id, debug_id, content_empty, "new block");
        drop(st);
        if let Some(retired_block) = retired_block {
            self.retire_styled_blocks(RetiredStyledBlocks::One(retired_block));
        }
        id
    }

    /// Updates the content of an existing block (or inserts it at the given
    /// id).
    pub fn set_block(&self, id: BlockId, block: impl Into<StyledBlock>) {
        self.set_block_inner(id, block, false, None);
    }

    /// Current width, height, and whether to capture fitted completion labels.
    pub fn completion_layout(&self) -> (usize, usize, bool) {
        let st = self.lock();
        (
            st.terminal.width,
            st.terminal.height,
            st.terminal.accessibility.is_some(),
        )
    }

    /// Publish the rendered block and its fitted option labels atomically.
    pub fn set_completion_block(
        &self,
        id: BlockId,
        block: StyledBlock,
        width: usize,
        rows: Option<Vec<CompletionOption>>,
    ) {
        self.set_block_inner(id, block, false, rows.map(|rows| (width, rows)));
    }

    /// Updates a block and reports whether an already-rendered reference
    /// changed.
    pub fn set_block_with_presentation_delta(
        &self,
        id: BlockId,
        block: impl Into<StyledBlock>,
    ) -> bool {
        self.set_block_inner(id, block, true, None)
    }

    /// Applies one block update with optional presentation comparison.
    fn set_block_inner(
        &self,
        id: BlockId,
        block: impl Into<StyledBlock>,
        observe_delta: bool,
        menu: Option<(usize, Vec<CompletionOption>)>,
    ) -> bool {
        let _transaction = self.output_transaction_barrier();
        let block = OutputBlock::from(block);
        let content_empty = block.is_empty();
        let mut st = self.lock();
        if let Some(session) = st.terminal.accessibility.as_mut() {
            if let Some((width, rows)) = menu {
                session.set_menu(id, width, rows);
            } else {
                session.remove(id);
            }
        }
        let history_refs = st.layout.history_refs.get(&id).copied();
        if (observe_delta || history_refs.is_some()) && st.layout.blocks.get(&id) == Some(&block) {
            drop(st);
            self.retire_styled_blocks(RetiredStyledBlocks::One(block));
            return false;
        }
        let presentation_changed = observe_delta && st.block_is_visible(id);
        let retired_block = st.layout.blocks.insert(id, block);
        st.layout
            .block_debug_ids
            .entry(id)
            .or_insert_with(|| format!("set-block-{}", id.0));
        // Walk back from the tail, where tool placeholders usually live. The
        // reference count tells us when we've reached the earliest occurrence.
        if let Some(first_entry) = history_refs.and_then(|count| {
            st.layout
                .history
                .iter()
                .enumerate()
                .rev()
                .filter(|&(_, entry)| *entry == id)
                .nth(count - 1)
                .map(|(index, _)| index)
        }) {
            st.mark_history_dirty_from(first_entry);
        }
        tracing::trace!(target: "tau_cli_term_raw::blocks", ?id, content_empty, "set block");
        drop(st);
        if let Some(retired_block) = retired_block {
            self.retire_styled_blocks(RetiredStyledBlocks::One(retired_block));
        }
        presentation_changed
    }

    /// Removes a block from the central store and every zone that references
    /// it.
    pub fn remove_block(&self, id: BlockId) {
        self.remove_block_inner(id, false);
    }

    /// Removes a block and reports whether any rendered zone referenced it.
    pub fn remove_block_with_presentation_delta(&self, id: BlockId) -> bool {
        self.remove_block_inner(id, true)
    }

    /// Applies one removal with optional presentation inspection.
    fn remove_block_inner(&self, id: BlockId, observe_delta: bool) -> bool {
        let _transaction = self.output_transaction_barrier();
        let mut st = self.lock();
        if let Some(session) = st.terminal.accessibility.as_mut() {
            session.remove(id);
        }
        let (presentation_changed, retired_block) = st.remove_block(id, observe_delta);
        drop(st);
        if let Some(retired_block) = retired_block {
            self.retire_styled_blocks(RetiredStyledBlocks::One(retired_block));
        }
        presentation_changed
    }

    // --- Zone lists ---

    /// Appends a block id to the history (persistent output).
    pub fn push_history(&self, id: BlockId) {
        let _transaction = self.output_transaction_barrier();
        let mut st = self.lock();
        st.append_history(id);
        tracing::trace!(target: "tau_cli_term_raw::blocks", ?id, zone = "history", "push block zone");
    }

    /// Appends a block id to the above-active zone (if not already
    /// present).
    pub fn push_above_active(&self, id: BlockId) {
        self.push_above_active_inner(id);
    }

    /// Adds an active block and reports whether its rendered zone changed.
    pub fn push_above_active_with_presentation_delta(&self, id: BlockId) -> bool {
        self.push_above_active_inner(id)
    }

    /// Applies one active-zone insertion and reports its exact delta.
    fn push_above_active_inner(&self, id: BlockId) -> bool {
        let _transaction = self.output_transaction_barrier();
        let mut st = self.lock();
        if !st.layout.above_active.contains(&id) {
            st.layout.above_active.push(id);
            tracing::trace!(target: "tau_cli_term_raw::blocks", ?id, zone = "above_active", "push block zone");
            true
        } else {
            false
        }
    }

    /// Inserts a block id into the above-active zone before the first matching
    /// anchor block, or appends it when none of the anchors are active.
    ///
    /// Existing references to `id` are moved rather than duplicated. This keeps
    /// callers from rebuilding the whole output snapshot when they need a
    /// stable sub-order inside the bottom-anchored live block area.
    pub fn push_above_active_before_any<I>(&self, id: BlockId, anchors: I)
    where
        I: IntoIterator<Item = BlockId>,
    {
        self.push_above_active_before_any_inner(id, anchors, false);
    }

    /// Reorders an active block and reports whether the rendered order changed.
    pub fn push_above_active_before_any_with_presentation_delta<I>(
        &self,
        id: BlockId,
        anchors: I,
    ) -> bool
    where
        I: IntoIterator<Item = BlockId>,
    {
        self.push_above_active_before_any_inner(id, anchors, true)
    }

    /// Applies one active-zone reorder with optional comparison.
    fn push_above_active_before_any_inner<I>(
        &self,
        id: BlockId,
        anchors: I,
        observe_delta: bool,
    ) -> bool
    where
        I: IntoIterator<Item = BlockId>,
    {
        let _transaction = self.output_transaction_barrier();
        let anchors = anchors.into_iter().collect::<HashSet<_>>();
        let mut st = self.lock();
        let previous = observe_delta.then(|| st.layout.above_active.clone());
        st.layout.above_active.retain(|&x| x != id);
        let insert_at = st
            .layout
            .above_active
            .iter()
            .position(|active_id| anchors.contains(active_id))
            .unwrap_or(st.layout.above_active.len());
        st.layout.above_active.insert(insert_at, id);
        tracing::trace!(target: "tau_cli_term_raw::blocks", ?id, zone = "above_active", "insert block zone");
        previous.is_some_and(|previous| st.layout.above_active != previous)
    }

    /// Removes a block id from the above-active zone.
    pub fn remove_above_active(&self, id: BlockId) {
        let _transaction = self.output_transaction_barrier();
        self.lock().layout.above_active.retain(|&x| x != id);
        tracing::trace!(target: "tau_cli_term_raw::blocks", ?id, zone = "above_active", "remove block zone");
    }

    /// Appends a block id to the above-sticky zone (if not already
    /// present).
    pub fn push_above_sticky(&self, id: BlockId) {
        let _transaction = self.output_transaction_barrier();
        let mut st = self.lock();
        if !st.layout.above_sticky.contains(&id) {
            st.layout.above_sticky.push(id);
            tracing::trace!(target: "tau_cli_term_raw::blocks", ?id, zone = "above_sticky", "push block zone");
        }
    }

    /// Removes a block id from the above-sticky zone.
    pub fn remove_above_sticky(&self, id: BlockId) {
        let _transaction = self.output_transaction_barrier();
        self.lock().layout.above_sticky.retain(|&x| x != id);
        tracing::trace!(target: "tau_cli_term_raw::blocks", ?id, zone = "above_sticky", "remove block zone");
    }

    /// Appends a block id to the suggestions zone (if not already
    /// present). Rendered between the prompt and below blocks.
    pub fn push_suggestions(&self, id: BlockId) {
        let _transaction = self.output_transaction_barrier();
        let mut st = self.lock();
        if !st.layout.suggestions.contains(&id) {
            st.layout.suggestions.push(id);
            tracing::trace!(target: "tau_cli_term_raw::blocks", ?id, zone = "suggestions", "push block zone");
        }
    }

    /// Removes a block id from the suggestions zone.
    pub fn remove_suggestions(&self, id: BlockId) {
        let _transaction = self.output_transaction_barrier();
        self.lock().layout.suggestions.retain(|&x| x != id);
        tracing::trace!(target: "tau_cli_term_raw::blocks", ?id, zone = "suggestions", "remove block zone");
    }

    /// Appends a block id to the below zone (if not already present).
    pub fn push_below(&self, id: BlockId) {
        self.push_below_inner(id);
    }

    /// Adds a below-prompt block and reports whether its rendered zone changed.
    pub fn push_below_with_presentation_delta(&self, id: BlockId) -> bool {
        self.push_below_inner(id)
    }

    /// Applies one below-zone insertion and reports its exact delta.
    fn push_below_inner(&self, id: BlockId) -> bool {
        let _transaction = self.output_transaction_barrier();
        let mut st = self.lock();
        if !st.layout.below.contains(&id) {
            st.layout.below.push(id);
            tracing::trace!(target: "tau_cli_term_raw::blocks", ?id, zone = "below", "push block zone");
            true
        } else {
            false
        }
    }

    /// Removes a block id from the below zone.
    pub fn remove_below(&self, id: BlockId) {
        let _transaction = self.output_transaction_barrier();
        self.lock().layout.below.retain(|&x| x != id);
        tracing::trace!(target: "tau_cli_term_raw::blocks", ?id, zone = "below", "remove block zone");
    }

    // --- Convenience ---

    /// Creates a new block and appends it to the history.
    /// Triggers a redraw automatically.
    pub fn print_output(
        &self,
        debug_id: impl Into<String>,
        block: impl Into<OutputBlock>,
    ) -> BlockId {
        let _transaction = self.output_transaction_barrier();
        let mut st = self.lock();
        let id = st.alloc_id();
        let debug_id = debug_id.into();
        let block = block.into();
        let content_empty = block.is_empty();
        let retired_block = st.layout.blocks.insert(id, block);
        st.layout.block_debug_ids.insert(id, debug_id.clone());
        st.append_history(id);
        tracing::trace!(target: "tau_cli_term_raw::blocks", ?id, debug_id, content_empty, zone = "history", "print output");
        let notify = Self::request_redraw_locked(&mut st);
        drop(st);
        if let Some(retired_block) = retired_block {
            self.retire_styled_blocks(RetiredStyledBlocks::One(retired_block));
        }
        if notify {
            self.release_redraw_notification();
        }
        id
    }

    /// Updates the left prompt prefix.
    pub fn set_left_prompt(&self, text: impl Into<StyledText>) {
        let mut st = self.lock();
        st.editor.left_prompt = text.into();
        st.editor.modal_prompts = None;
        st.ensure_input_cursor_visible();
    }

    /// Updates the ordinary/Insert, Helix Normal, and Helix Select prompt
    /// prefixes.
    pub fn set_modal_left_prompts(
        &self,
        insert: StyledText,
        normal: StyledText,
        select: StyledText,
    ) {
        let mut st = self.lock();
        st.editor.left_prompt = insert;
        st.editor.modal_prompts = Some(prompt_editor_state::ModalPrompts { normal, select });
        st.refresh_modal_prompt_geometry();
    }

    /// Returns a clone of the current input buffer.
    pub fn get_buffer(&self) -> String {
        self.lock().editor.buffer.clone()
    }

    /// Captures the current input and its sticky copy protection under one
    /// lock.
    pub fn draft_snapshot(&self) -> (String, bool) {
        let st = self.lock();
        (st.editor.buffer.clone(), st.editor.modal.copy_blocked)
    }

    /// Enables large-paste interception for an application that handles
    /// uploads.
    pub fn enable_paste_uploads(&self, threshold: usize) {
        self.lock().editor.paste_upload_threshold = Some(threshold);
    }

    /// Delivers a content-free upload outcome to the sole editor input owner.
    ///
    /// Success contains only the reference to insert, never original bytes.
    /// Late outcomes after cancellation or a later retry are ignored.
    pub fn finish_paste_upload(&self, id: u64, result: Result<String, String>) {
        let _ = self
            .input_tx
            .send(InputMessage::Raw(RawEvent::PasteUploadFinished {
                id,
                result,
            }));
    }

    /// Returns the current cursor position in bytes.
    pub fn get_cursor(&self) -> usize {
        self.lock().editor.cursor
    }

    /// Preserve pending editor recovery across these display-only bindings.
    /// Their handlers must never mutate the editor or change the input target.
    pub fn set_display_only_actions(&self, actions: &'static [&'static str]) {
        self.lock().editor.display_actions = actions;
    }

    /// Returns the current monotonic editor revision.
    pub fn get_buffer_revision(&self) -> u64 {
        self.lock().editor.revision
    }

    /// Returns the exact editor revision captured after the most recent raw
    /// line submission cleared the prompt.
    pub fn last_submitted_buffer_revision(&self) -> Option<u64> {
        self.lock()
            .editor
            .last_submission
            .as_ref()
            .map(|submission| submission.revision)
    }

    /// Returns the safe history spelling captured for the last submitted line,
    /// independent of edits or recovery of the active buffer since submission.
    pub fn last_submitted_history_replacement(&self) -> Option<String> {
        self.lock()
            .editor
            .last_submission
            .as_ref()
            .and_then(|submission| submission.history_replacement.clone())
    }

    /// Replaces the input buffer and cursor position. Also clears
    /// any active history-navigation, completion menu, and prompt undo
    /// state — an external buffer set is treated as a fresh starting
    /// point.
    pub fn set_buffer(&self, text: String, cursor: usize) {
        let mut st = self.lock();
        if st.editor.pending_paste.is_some() || st.editor.clipboard.busy() {
            return;
        }
        st.replace_buffer(text, cursor);
    }

    /// Replaces the input buffer only if no raw or external editor mutation has
    /// occurred since `expected_revision`.
    pub fn set_buffer_if_revision(
        &self,
        expected_revision: u64,
        text: String,
        cursor: usize,
    ) -> bool {
        self.replace_buffer_if_revision(expected_revision, text, cursor, false)
    }

    /// Restores a rejected submission without overwriting newer edits and
    /// reinstates the protection captured for that exact submission.
    pub fn restore_submitted_buffer(&self, expected_revision: u64, text: String) -> bool {
        let cursor = text.len();
        self.replace_buffer_if_revision(expected_revision, text, cursor, true)
    }

    fn replace_buffer_if_revision(
        &self,
        expected_revision: u64,
        text: String,
        cursor: usize,
        restoring_submission: bool,
    ) -> bool {
        let mut st = self.lock();
        if st.editor.pending_paste.is_some()
            || st.editor.clipboard.busy()
            || st.editor.revision != expected_revision
        {
            return false;
        }
        if restoring_submission
            && st
                .editor
                .last_submission
                .as_ref()
                .is_some_and(|submission| {
                    submission.revision == expected_revision && submission.copy_blocked
                })
        {
            st.editor.modal.copy_blocked = true;
        }
        st.replace_buffer(text, cursor);
        true
    }

    /// Recalls a queued prompt before the current draft, matching
    /// prompt-history navigation so pressing Down restores the draft that
    /// was present at recall time.
    pub fn recall_prompt_before_current(&self, text: String) -> bool {
        let mut st = self.lock();
        if st.editor.pending_paste.is_some() || st.editor.clipboard.busy() {
            drop(st);
            self.preserve_recalled_prompt(text);
            return false;
        }
        st.editor.revision = st.editor.revision.wrapping_add(1);
        st.advance_completion_generation();
        st.insert_before_current(
            HistoryNavEntry {
                draft: PromptDraft::submitted(text),
                source_index: None,
            },
            true,
        );
        true
    }

    /// Serialize history insertion after any submitted line's canonicalization
    /// and redaction by the input owner.
    pub fn preserve_recalled_prompt(&self, text: String) {
        let _ = self
            .input_tx
            .send(InputMessage::Raw(RawEvent::PreserveRecalledPrompt(text)));
    }

    /// Replaces the input buffer and cursor position without clearing
    /// prompt undo history.
    ///
    /// Record the previous draft only when the replacement can be applied.
    /// Active history navigation and completion are still closed because
    /// the replacement becomes the new editable draft.
    pub fn set_buffer_preserving_undo(&self, text: String, cursor: usize) {
        let mut st = self.lock();
        if st.editor.pending_paste.is_some() || st.editor.clipboard.busy() {
            return;
        }
        st.record_undo();
        st.editor.revision = st.editor.revision.wrapping_add(1);
        st.advance_completion_generation();
        let new_cursor = clamp_cursor_to_grapheme_boundary(&text, cursor);
        st.editor.buffer = text;
        let abandoned_history_nav = st.editor.history_nav.take().is_some();
        st.editor.completion = None;
        st.write_cursor(new_cursor);
        if abandoned_history_nav {
            st.limit_input_history();
        }
    }

    /// Snapshot of the open completion menu, if any. Returns `None`
    /// when no menu is showing.
    pub fn completion_state(&self) -> Option<CompletionView> {
        let st = self.lock();
        st.editor.completion.as_ref().map(|c| CompletionView {
            candidates: c.candidates.clone(),
            selected: c.selected,
        })
    }

    /// Updates the right prompt.
    pub fn set_right_prompt(&self, text: impl Into<StyledText>) {
        self.lock().editor.right_prompt = text.into();
    }

    /// Updates the placeholder shown when the input buffer is empty.
    pub fn set_input_placeholder(&self, text: impl Into<StyledText>) {
        self.lock().editor.input_placeholder = text.into();
    }

    /// Sets the fallback input background and selection highlight together.
    pub fn set_input_styles(&self, background: Option<Color>, selection: Option<Style>) {
        let mut st = self.lock();
        st.editor.input_background = background;
        st.editor.selection_style = selection;
    }

    /// Enables or disables the compact hidden-row indicator for capped prompt
    /// input.
    pub fn set_prompt_scroll_indicator(&self, enabled: bool) {
        let mut st = self.lock();
        st.editor.show_prompt_scroll_indicator = enabled;
        st.ensure_input_cursor_visible();
    }

    /// Queues a terminal bell to be written by the redraw thread on its next
    /// pass. Goes through the redraw loop so the byte never interleaves with an
    /// in-flight frame.
    pub fn print_terminal_bell(&self) {
        self.queue_terminal_side_effect("\x07");
    }

    /// Queues an iTerm2 OSC 1337 `SetUserVar` side effect.
    ///
    /// `name` must be non-empty printable ASCII, must not contain `=`, and must
    /// be at most 128 bytes. Invalid names are skipped and logged without
    /// echoing the invalid bytes. When `in_tmux` is true, the OSC is wrapped in
    /// a tmux passthrough DCS sequence so the outer terminal receives it.
    ///
    /// `value` is base64-encoded before being written. Invalid `name` values
    /// are rejected and logged rather than emitted because OSC names are
    /// structural escape-sequence fields.
    pub fn print_osc1337_set_user_var(&self, name: &str, value: &str, in_tmux: bool) {
        if let Err(error) = validate_osc1337_name(name) {
            tracing::warn!(
                target: "tau_cli_term_raw::terminal_side_effect",
                name_len = name.len(),
                error,
                "skipping invalid OSC 1337 SetUserVar side effect"
            );
            return;
        }
        let encoded = {
            use base64::Engine as _;
            path_base64_engine::general_purpose::STANDARD.encode(value.as_bytes())
        };
        let sequence = if in_tmux {
            format!("\x1bPtmux;\x1b\x1b]1337;SetUserVar={name}={encoded}\x07\x1b\\")
        } else {
            format!("\x1b]1337;SetUserVar={name}={encoded}\x07")
        };
        self.queue_terminal_side_effect(sequence);
    }

    /// Requests a changed OSC 7501 report, outside the transcript and screen
    /// frame.
    pub fn set_program_status(&self, status: ProgramStatus) {
        let notify = {
            let mut st = self.lock();
            if !st.terminal.program_status.enabled
                || st.terminal.program_status.desired == Some(status)
            {
                return;
            }
            st.terminal.program_status.desired = Some(status);
            Self::request_redraw_locked(&mut st)
        };
        if notify {
            self.release_redraw_notification();
        }
    }

    fn queue_terminal_side_effect(&self, sequence: impl Into<String>) {
        let notify = {
            let mut st = self.lock();
            st.terminal.pending_raw.push(sequence.into());
            Self::request_redraw_locked(&mut st)
        };
        if notify {
            self.release_redraw_notification();
        }
    }
}

fn validate_osc1337_name(name: &str) -> Result<(), &'static str> {
    if name.is_empty() {
        return Err("name must not be empty");
    }
    if name.len() > 128 {
        return Err("name must be at most 128 bytes");
    }
    if !name
        .bytes()
        .all(|b| (0x20..=0x7e).contains(&b) && b != b'=')
    {
        return Err("name must be printable ASCII without '='");
    }
    Ok(())
}

/// Raw terminal events from crossterm or a virtual test input channel.
pub enum RawEvent {
    /// DA1 response, including OSC 508 negotiation and drain fences.
    PrimaryDeviceAttributes,
    /// Whether mode 2508 is supported.
    AccessibilityMode(bool),
    /// Private CSI 508 parameters, excluding the introducer.
    Accessibility(Vec<u16>),
    /// Save a stale or busy recall without replacing the editor.
    PreserveRecalledPrompt(String),
    /// Payload-free export outcome from the bounded writer transaction.
    ClipboardExportNotice(String),
    /// Raw OSC body from the sole terminal reader; never logged.
    Osc(Vec<u8>),
    /// Private mode 5522 capability report mapped by the reader.
    ClipboardModeReport(bool),
    /// Wakeup for bounded clipboard acquisition/probe deadlines.
    ClipboardDeadline,
    /// Directed local upload completion; contains reference or diagnostic only.
    PasteUploadFinished {
        /// Exact attempt identity.
        id: u64,
        /// Reference to insert, or failure retaining the source for retry.
        result: Result<String, String>,
    },
    /// A decoded key press from crossterm.
    Key(KeyEvent),
    /// Terminal resize event with width and height in cells.
    Resize(u16, u16),
    /// Terminal focus changed.
    FocusChanged {
        /// True when focus was gained; false when it was lost.
        focused: bool,
    },
    /// One bracketed paste. The whole pasted string is delivered
    /// atomically so a multi-line paste doesn't trigger Enter on
    /// embedded newlines.
    Paste(String),
    /// Re-evaluate the completion source without treating it as user input.
    CompletionRefresh,
    /// Re-evaluate completion only if the captured interaction is still
    /// current.
    CompletionRefreshIfGeneration(u64),
    /// Sync a retired menu and propagate any restored draft to the caller.
    CompletionRetired {
        /// Interaction after retiring the menu.
        generation: u64,
        /// Whether retirement restored a preview.
        preview: bool,
    },
}

enum InputMessage {
    /// A raw terminal event to process unless sticky shutdown/EOF already won.
    Raw(RawEvent),
    /// A real-terminal reader result that retires the in-flight reader marker.
    RealRaw(RawEvent),
    /// Wake the receiver and transition it to sticky EOF.
    Shutdown,
    /// Wake the input owner to re-evaluate an already-open completion menu.
    RefreshCompletion,
    /// Wake the input owner for a generation-guarded completion refresh.
    RefreshCompletionIfGeneration(u64),
    /// A real-terminal reader error that retires the in-flight reader marker.
    RealError(io::Error),
    /// A cooperative poll slice finished without a complete public event.
    RealIdle,
}

/// Starts exactly one real-terminal reader until its result reaches the input
/// owner, even if non-input wakeups arrive in the meantime.
fn spawn_real_reader_if_needed(
    in_flight: &Arc<path_std_sync_atomic::AtomicBool>,
    tx: path_std_sync::mpsc::Sender<InputMessage>,
    read: impl FnOnce() -> io::Result<Option<RawEvent>> + Send + 'static,
) -> Option<JoinHandle<()>> {
    if in_flight
        .compare_exchange(
            false,
            true,
            path_std_sync_atomic::Ordering::AcqRel,
            path_std_sync_atomic::Ordering::Acquire,
        )
        .is_err()
    {
        return None;
    }
    Some(thread::spawn(move || {
        let message = match read() {
            Ok(Some(raw)) => InputMessage::RealRaw(raw),
            Ok(None) => InputMessage::RealIdle,
            Err(error) => InputMessage::RealError(error),
        };
        let _ = tx.send(message);
    }))
}

/// Retires a consumed real-terminal reader result on its owning input thread.
fn finish_real_reader(in_flight: &path_std_sync_atomic::AtomicBool) {
    in_flight.store(false, path_std_sync_atomic::Ordering::Release);
}

/// The first reported output failure that permanently stops one terminal
/// attachment.
#[derive(Clone, Debug)]
struct OutputFailure {
    /// Original standard I/O error classification.
    kind: io::ErrorKind,
    /// Stable error text retained after the originating error is consumed.
    message: String,
}

impl OutputFailure {
    /// Captures an output error for later delivery to the input owner.
    fn new(error: io::Error) -> Self {
        Self {
            kind: error.kind(),
            message: error.to_string(),
        }
    }

    /// Reconstructs an I/O error carrying the attachment-failure marker.
    fn io_error(&self) -> io::Error {
        io::Error::new(self.kind, self.clone())
    }
}

impl std::fmt::Display for OutputFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "terminal output failed: {}", self.message)
    }
}

impl std::error::Error for OutputFailure {}

/// Returns whether an I/O error reports fail-stop of this terminal attachment.
#[must_use]
pub fn is_output_failure(error: &io::Error) -> bool {
    error
        .get_ref()
        .is_some_and(|source| source.is::<OutputFailure>())
}

/// The terminal prompt engine.
///
/// Owns the input event loop. Call [`Term::get_next_event`] in a loop to
/// drive it.
///
/// Real terminals retain one cooperative poll/read helper at a time. Shutdown
/// and local wakeups share its result channel; foreground handoff must confirm
/// helper termination and any native clipboard fence before releasing input.
///
/// Virtual terminals (tests) use the injected channel branch.
pub struct Term {
    /// Cloneable handle exposing zone/buffer mutators. `Term` derefs
    /// to this so callers can use `term.print_output(...)` etc.
    /// without going through an explicit `.handle()` accessor.
    handle: TermHandle,
    /// Receives raw input, read errors, and shutdown wakeups.
    input_rx: path_std_sync::mpsc::Receiver<InputMessage>,
    /// Keeps one real-terminal read alive across non-input wakeups.
    real_read_in_flight: Arc<path_std_sync_atomic::AtomicBool>,
    /// Retained helper; only a confirmed-finished thread may be joined.
    real_reader: RefCell<Option<JoinHandle<()>>>,
    /// Ordinary events preserved while proving a foreground handoff boundary.
    staged_input: RefCell<VecDeque<RawEvent>>,
    /// A staged foreground request must not become a delayed automatic launch.
    staged_request: LocalCell<bool>,
    /// A late helper result belongs to the failed attempt, not a fresh retry.
    real_reader_handoff: LocalCell<bool>,
    /// Redraw thread handle — taken and joined on drop.
    redraw_thread: Option<JoinHandle<()>>,
    /// Whether to disable raw mode on drop (false for virtual terms).
    owns_raw_mode: bool,
    /// Immutable terminal behavior selected before raw mode was acquired.
    terminal_options: TerminalOptions,
    /// Plugged in by callers that want completion. When `None`, the
    /// completion menu never opens; Tab/Esc are no-ops.
    completion_source: Option<Box<dyn CompletionSource>>,
    /// Plugged in by callers that want prompt key bindings.
    bindings: HashMap<KeyBinding, String>,
    /// Whether a high-level owner will finalize each submitted entry before
    /// its raw history can evict older entries.
    defer_submitted_input_history_limit: bool,
}

impl std::ops::Deref for Term {
    type Target = TermHandle;
    fn deref(&self) -> &TermHandle {
        &self.handle
    }
}

impl Term {
    /// Creates a new terminal prompt.
    ///
    /// Enters raw mode with `terminal_options` and spawns the redraw thread.
    /// Returns the prompt engine and a cloneable [`TermHandle`].
    ///
    /// # Errors
    ///
    /// Returns terminal I/O errors from enabling raw mode or terminal input
    /// features. If feature setup fails after raw mode was enabled, raw mode is
    /// disabled on a best-effort basis before returning the error.
    pub fn new(
        left_prompt: impl Into<StyledText>,
        terminal_options: TerminalOptions,
    ) -> io::Result<(Self, TermHandle)> {
        let (width, height) = term_size();
        let mut state = SharedState::new(width, height, left_prompt.into());
        state.editor.modal.set_enabled(terminal_options.helix_dpc);
        state.terminal.program_status.enabled = io::stdout().is_terminal();
        if cfg!(unix)
            && state.terminal.program_status.enabled
            && std::env::var("TAU_OSC508").as_deref() == Ok("1")
        {
            state.terminal.accessibility = Some(Box::default());
        }
        state.terminal.configured_cursor_shape = terminal_options.cursor_shape;
        let cursor_shape = state.prompt_cursor_shape();
        let state = Arc::new(Mutex::new(state));

        let (redraw_tx, redraw_rx) = tau_blocking_notify_channel::channel();
        let sync_condvar = Arc::new(path_std_sync::Condvar::new());
        let (input_tx, input_rx) = path_std_sync::mpsc::channel();

        terminal::enable_raw_mode()?;
        // Opt into bracketed paste so the terminal wraps pasted content
        // in `ESC[200~` / `ESC[201~` and crossterm surfaces it as one
        // `CtEvent::Paste(String)` instead of a stream of individual
        // KeyEvents (which, without bracketed paste, leaked literal
        // escape-sequence bytes into the input buffer).
        //
        // Also push the kitty keyboard protocol's
        // `DISAMBIGUATE_ESCAPE_CODES` flag so the terminal sends
        // distinct sequences for combos like `Shift+Enter` /
        // `Ctrl+Enter` that vanilla terminals collapse into a bare
        // `\r`. Terminals that don't implement the protocol silently
        // ignore the escape and we keep the legacy behavior.
        if let Err(error) =
            initialize_terminal_features(&mut io::stdout(), cursor_shape, terminal_options)
        {
            let _ = terminal::disable_raw_mode();
            return Err(error);
        }

        let redraw_state = Arc::clone(&state);
        let redraw_writer: Box<dyn Write + Send> = Box::new(io::stdout());
        let redraw_sync_cv = Arc::clone(&sync_condvar);
        let redraw_input_tx = input_tx.clone();
        let redraw_thread = thread::spawn(move || {
            redraw_loop(
                redraw_state,
                redraw_rx,
                redraw_writer,
                redraw_input_tx,
                &redraw_sync_cv,
            );
        });

        let handle = TermHandle {
            state,
            output_transaction: Arc::new(Mutex::new(())),
            sync_condvar,
            redraw: redraw_tx,
            input_tx,
            output_snapshot_count: Arc::new(path_std_sync_atomic::AtomicU64::new(0)),
            output_snapshot_take_count: Arc::new(path_std_sync_atomic::AtomicU64::new(0)),
            #[cfg(feature = "redraw-test-counter")]
            redraw_request_count: Arc::new(path_std_sync_atomic::AtomicU64::new(0)),
            #[cfg(test)]
            retirement_probe_count: Arc::new(path_std_sync_atomic::AtomicU64::new(0)),
        };

        handle
            .lock()
            .editor
            .clipboard
            .probe(path_std_time::Instant::now());
        handle.release_redraw_notification();

        Ok((
            Self {
                handle: handle.clone(),
                input_rx,
                real_read_in_flight: Arc::new(path_std_sync_atomic::AtomicBool::new(false)),
                real_reader: RefCell::new(None),
                staged_input: RefCell::new(VecDeque::new()),
                staged_request: LocalCell::new(false),
                real_reader_handoff: LocalCell::new(false),
                redraw_thread: Some(redraw_thread),
                owns_raw_mode: true,
                terminal_options,
                completion_source: None,
                bindings: HashMap::new(),
                defer_submitted_input_history_limit: false,
            },
            handle,
        ))
    }

    /// Creates a virtual terminal for testing.
    ///
    /// No raw mode, no crossterm input reader. Output goes to the
    /// provided writer (e.g. a pipe). Input is injected via the
    /// returned `Sender<RawEvent>`. Dropping every returned sender closes
    /// virtual input and makes later reads return sticky [`Event::Eof`].
    pub fn new_virtual(
        width: usize,
        height: usize,
        left_prompt: impl Into<StyledText>,
        output: Box<dyn Write + Send>,
        cursor_shape: CursorShape,
    ) -> (Self, TermHandle, path_std_sync::mpsc::Sender<RawEvent>) {
        Self::new_virtual_with_options(
            width,
            height,
            left_prompt,
            output,
            TerminalOptions {
                cursor_shape,
                ..TerminalOptions::default()
            },
        )
    }

    /// Creates a virtual terminal with the same editing options as a real one.
    pub fn new_virtual_with_options(
        width: usize,
        height: usize,
        left_prompt: impl Into<StyledText>,
        output: Box<dyn Write + Send>,
        terminal_options: TerminalOptions,
    ) -> (Self, TermHandle, path_std_sync::mpsc::Sender<RawEvent>) {
        let mut state = SharedState::new(width, height, left_prompt.into());
        state.editor.modal.set_enabled(terminal_options.helix_dpc);
        state.terminal.program_status.enabled = true;
        state.terminal.configured_cursor_shape = terminal_options.cursor_shape;
        let state = Arc::new(Mutex::new(state));

        let (redraw_tx, redraw_rx) = tau_blocking_notify_channel::channel();
        let sync_condvar = Arc::new(path_std_sync::Condvar::new());
        let (input_tx, input_rx) = path_std_sync::mpsc::channel();

        let redraw_state = Arc::clone(&state);
        let redraw_sync_cv = Arc::clone(&sync_condvar);
        let redraw_input_tx = input_tx.clone();
        let redraw_thread = thread::spawn(move || {
            redraw_loop(
                redraw_state,
                redraw_rx,
                output,
                redraw_input_tx,
                &redraw_sync_cv,
            );
        });

        let (term_input_tx, term_input_rx) = path_std_sync::mpsc::channel();
        let virtual_input_tx = input_tx.clone();
        thread::spawn(move || {
            while let Ok(raw) = term_input_rx.recv() {
                if virtual_input_tx.send(InputMessage::Raw(raw)).is_err() {
                    break;
                }
            }
            let _ = virtual_input_tx.send(InputMessage::Shutdown);
        });

        let handle = TermHandle {
            state,
            output_transaction: Arc::new(Mutex::new(())),
            sync_condvar,
            redraw: redraw_tx,
            input_tx,
            output_snapshot_count: Arc::new(path_std_sync_atomic::AtomicU64::new(0)),
            output_snapshot_take_count: Arc::new(path_std_sync_atomic::AtomicU64::new(0)),
            #[cfg(feature = "redraw-test-counter")]
            redraw_request_count: Arc::new(path_std_sync_atomic::AtomicU64::new(0)),
            #[cfg(test)]
            retirement_probe_count: Arc::new(path_std_sync_atomic::AtomicU64::new(0)),
        };

        handle.release_redraw_notification();

        let term = Self {
            handle: handle.clone(),
            input_rx,
            real_read_in_flight: Arc::new(path_std_sync_atomic::AtomicBool::new(false)),
            real_reader: RefCell::new(None),
            staged_input: RefCell::new(VecDeque::new()),
            staged_request: LocalCell::new(false),
            real_reader_handoff: LocalCell::new(false),
            redraw_thread: Some(redraw_thread),
            owns_raw_mode: false,
            terminal_options,
            completion_source: None,
            bindings: HashMap::new(),
            defer_submitted_input_history_limit: false,
        };

        (term, handle, term_input_tx)
    }

    /// Returns a reference to the embedded [`TermHandle`]. Most
    /// callers can simply call handle methods through `Term`'s
    /// `Deref<Target = TermHandle>` instead.
    pub fn handle(&self) -> &TermHandle {
        &self.handle
    }

    /// Defers submitted-input retention until the high-level owner has
    /// canonicalized or redacted the entry.
    pub fn defer_submitted_input_history_limit(&mut self) {
        self.defer_submitted_input_history_limit = true;
    }

    /// Narrows raw-history bytes for a focused cross-crate test.
    #[cfg(feature = "history-retention-test-support")]
    #[doc(hidden)]
    pub fn set_input_history_max_bytes_for_test(&mut self, max_bytes: usize) {
        self.handle.lock().input_history_limit_override = Some(InputHistoryLimits {
            max_entries: INPUT_HISTORY_MAX_ENTRIES,
            max_bytes,
        });
    }

    /// Applies the raw input-history limit after a deferred submitted entry has
    /// reached its final canonical or redacted representation.
    pub fn finalize_submitted_input_history(&mut self) {
        let mut st = self.handle.lock();
        st.limit_input_history();
        st.editor.last_submitted_input_retained = st.editor.input_history.last().is_some();
    }

    /// Blocks until the next meaningful input event.
    ///
    /// Handles key editing internally (insert, delete, cursor movement)
    /// and only surfaces events the downstream cares about. Triggers
    /// a redraw before returning so internal state changes are visible.
    ///
    /// # Errors
    ///
    /// Returns terminal I/O errors from crossterm reading on real terminals.
    /// Both real and virtual terminals return the typed retained output failure
    /// after their redraw owner fail-stops. Virtual terminals otherwise return
    /// EOF when their injected input channel is disconnected.
    pub fn get_next_event(&self) -> io::Result<Event> {
        loop {
            let raw = match self.next_raw()? {
                Some(ev) => ev,
                None => return Ok(Event::Eof),
            };

            match raw {
                RawEvent::PreserveRecalledPrompt(text) => {
                    if text.is_empty() {
                        continue;
                    }
                    return Ok(self.handle.lock().preserve_recalled_prompt(text));
                }
                RawEvent::ClipboardExportNotice(notice) => return Ok(Event::Notice(notice)),
                RawEvent::Osc(body) => {
                    let notice = {
                        let mut st = self.handle.lock();
                        st.terminal
                            .clipboard_export
                            .as_ref()
                            .and_then(|export| export.receive(&body))
                            .map(|notice| st.terminal.finish_clipboard_export(notice))
                    };
                    if let Some(notice) = notice {
                        if let Some(notice) = notice {
                            return Ok(Event::Notice(notice));
                        }
                        self.handle.notify_redraw();
                        continue;
                    }
                    let effects = {
                        let mut st = self.handle.lock();
                        let busy = st.editor.pending_paste.is_some()
                            || st.terminal.clipboard_export.is_some()
                            || st.terminal.clipboard_export_inflight;
                        let effects =
                            st.editor
                                .clipboard
                                .receive(&body, path_std_time::Instant::now(), busy);
                        if st.editor.clipboard.busy() {
                            st.editor.ctrl_c_cancel_armed = false;
                        }
                        effects
                    };
                    if let Some(event) = self.apply_clipboard_effects(effects)? {
                        return Ok(event);
                    }
                }
                event @ (RawEvent::PrimaryDeviceAttributes
                | RawEvent::AccessibilityMode(_)
                | RawEvent::Accessibility(_)) => {
                    let wake = self
                        .handle
                        .lock()
                        .terminal
                        .accessibility
                        .as_mut()
                        .is_some_and(|session| session.receive(&event));
                    if wake {
                        self.handle.notify_redraw();
                    }
                }
                RawEvent::ClipboardModeReport(supported) => {
                    let effects = self
                        .handle
                        .lock()
                        .editor
                        .clipboard
                        .mode_report(supported, path_std_time::Instant::now());
                    self.apply_clipboard_effects(effects)?;
                }
                RawEvent::ClipboardDeadline => {
                    if self.handle.expire_clipboard_export() {
                        continue;
                    }
                    let effects = self
                        .handle
                        .lock()
                        .editor
                        .clipboard
                        .expire(path_std_time::Instant::now());
                    if let Some(event) = self.apply_clipboard_effects(effects)? {
                        return Ok(event);
                    }
                }
                RawEvent::Key(key) => {
                    if key.code == KeyCode::Char('c')
                        && key.modifiers.contains(KeyModifiers::CONTROL)
                        && self.handle.cancel_clipboard_export()
                    {
                        self.handle.lock().editor.ctrl_c_cancel_armed = false;
                        continue;
                    }
                    {
                        let mut st = self.handle.lock();
                        if st.editor.clipboard.busy() {
                            if key.code == KeyCode::Char('c')
                                && key.modifiers.contains(KeyModifiers::CONTROL)
                            {
                                st.editor.clipboard.reset();
                                drop(st);
                                self.write_clipboard_control(b"\x1b[?5522l\x1b[?5522$p")?;
                                self.handle
                                    .lock()
                                    .editor
                                    .clipboard
                                    .probe(path_std_time::Instant::now());
                                return Ok(Event::Notice(
                                    "Clipboard paste discarded; draft unchanged.".into(),
                                ));
                            }
                            continue;
                        }
                        if let Some(paste) = &st.editor.pending_paste {
                            if key.code == KeyCode::Char('c')
                                && key.modifiers.contains(KeyModifiers::CONTROL)
                            {
                                let id = paste.id;
                                st.editor.pending_paste = None;
                                drop(st);
                                self.handle.redraw();
                                return Ok(Event::PasteCancelled { id });
                            }
                            if key.code == KeyCode::Enter && paste.failed {
                                let content = paste.content.clone();
                                st.editor.next_paste_id += 1;
                                let id = st.editor.next_paste_id;
                                st.editor.pending_paste = Some(pending_paste::PendingPaste {
                                    id,
                                    content: content.clone(),
                                    failed: false,
                                });
                                drop(st);
                                self.handle.redraw();
                                return Ok(paste_upload_event(id, content));
                            }
                            // Upload ownership freezes edits, bindings,
                            // history,
                            // external editors, and submission alike.
                            continue;
                        }
                        // Carry retirement through exactly one key dispatch,
                        // including bindings handled above the raw terminal.
                        // Only an actual acceptance consumes it.
                        let retired = st
                            .editor
                            .retired_preview
                            .filter(|&generation| generation == st.editor.completion_generation);
                        st.advance_completion_generation();
                        st.editor.retired_preview = retired;
                        if key.code != KeyCode::Char('c')
                            || !key.modifiers.contains(KeyModifiers::CONTROL)
                        {
                            st.editor.ctrl_c_cancel_armed = false;
                        }
                        if let Some(event) = self.revision_neutral_key(&mut st, key) {
                            if let Some(event) = event {
                                drop(st);
                                self.handle.redraw();
                                return Ok(event);
                            }
                            continue;
                        }
                        st.editor.revision = st.editor.revision.wrapping_add(1);
                    }
                    if let Some(event) = self.handle_key(key)? {
                        self.handle.redraw();
                        return Ok(event);
                    }
                    self.handle.redraw();
                }
                RawEvent::Resize(w, h) => {
                    let (width, height) = {
                        let mut st = self.handle.lock();
                        let width = effective_resize_dimension(w, st.terminal.width);
                        let height = effective_resize_dimension(h, st.terminal.height);
                        st.terminal.width = width;
                        st.terminal.height = height;
                        st.ensure_input_cursor_visible();
                        (width, height)
                    };
                    self.handle.redraw();
                    return Ok(Event::Resize {
                        width: size_event_dimension(width),
                        height: size_event_dimension(height),
                    });
                }
                RawEvent::FocusChanged { focused } => {
                    if focused {
                        let effects = self
                            .handle
                            .lock()
                            .editor
                            .clipboard
                            .focus_gained(path_std_time::Instant::now());
                        self.apply_clipboard_effects(effects)?;
                    }
                    return Ok(Event::FocusChanged { focused });
                }
                RawEvent::Paste(text) => {
                    if self.handle.lock().terminal.clipboard_export.is_some() {
                        return Ok(Event::Notice(
                            "Clipboard export busy; wait or press Ctrl-C before pasting.".into(),
                        ));
                    }
                    if let Some(event) = self.apply_text_paste(text) {
                        return Ok(event);
                    }
                }
                RawEvent::PasteUploadFinished { id, result } => {
                    let mut st = self.handle.lock();
                    let Some(paste) = st
                        .editor
                        .pending_paste
                        .as_mut()
                        .filter(|paste| paste.id == id)
                    else {
                        continue;
                    };
                    match result {
                        Err(error) => {
                            paste.failed = true;
                            drop(st);
                            self.handle.redraw();
                            return Ok(Event::Notice(format!(
                                "Paste upload failed: {error}. Enter retries; Ctrl-C discards. Draft unchanged."
                            )));
                        }
                        Ok(reference) => {
                            st.editor.pending_paste = None;
                            st.editor.revision = st.editor.revision.wrapping_add(1);
                            st.advance_completion_generation();
                            st.record_undo();
                            let cursor = st.editor.cursor;
                            st.editor.buffer.insert_str(cursor, &reference);
                            st.write_after_insertion(cursor + reference.len());
                            st.finish_buffer_edit();
                        }
                    }
                    drop(st);
                    self.refresh_completion();
                    self.handle.redraw();
                    return Ok(Event::BufferChanged);
                }
                RawEvent::CompletionRefresh => {
                    let busy = {
                        let st = self.handle.lock();
                        st.editor.pending_paste.is_some()
                            || st.editor.clipboard.busy()
                            || st
                                .editor
                                .completion
                                .as_ref()
                                .is_some_and(|menu| menu.selected.is_some())
                    };
                    if busy {
                        continue;
                    }
                    self.refresh_completion();
                    self.handle.redraw();
                    return Ok(Event::CompletionRefresh);
                }
                RawEvent::CompletionRetired {
                    generation,
                    preview,
                } => {
                    if self.handle.completion_refresh_generation() == generation {
                        self.refresh_completion();
                    }
                    self.handle.redraw();
                    return Ok(if preview {
                        Event::BufferChanged
                    } else {
                        Event::CompletionRefresh
                    });
                }
                RawEvent::CompletionRefreshIfGeneration(generation) => {
                    let eligible = {
                        let st = self.handle.lock();
                        st.editor.pending_paste.is_none()
                            && !st.editor.clipboard.busy()
                            && st.editor.completion_generation == generation
                            && st
                                .editor
                                .completion
                                .as_ref()
                                .is_none_or(|menu| menu.selected.is_none())
                    };
                    if !eligible {
                        continue;
                    }
                    self.refresh_completion();
                    self.handle.redraw();
                    return Ok(Event::CompletionRefresh);
                }
            }
        }
    }

    /// Reads the next raw event, blocking until one arrives.
    ///
    /// Real terminals perform cooperative poll/read slices in one retained
    /// helper and wait on the channel shared with shutdown wakeups. Non-input
    /// wakeups never admit a competing reader. A result retires its admission
    /// marker; confirmed thread termination precedes the next helper or
    /// terminal handoff. Sticky shutdown ignores late results.
    fn next_raw(&self) -> io::Result<Option<RawEvent>> {
        loop {
            {
                let mut st = self.handle.lock();
                if let Some(error) = &st.terminal.output_failure {
                    return Err(error.io_error());
                }
                if st.terminal.input_shutdown {
                    return Ok(None);
                }
                // Real input already polls in bounded slices. If a failed
                // handoff left DA1 pending, resume after its reply or timeout.
                if !st.terminal.external_paused
                    && st
                        .terminal
                        .accessibility
                        .as_mut()
                        .is_some_and(|session| session.recover())
                {
                    drop(st);
                    self.handle.notify_redraw();
                }
            }
            if let Some(raw) = self.staged_input.borrow_mut().pop_front() {
                self.staged_request.set(true);
                return Ok(Some(raw));
            }

            if self.owns_raw_mode {
                self.start_real_reader();
            }

            let deadline = {
                let st = self.handle.lock();
                st.editor
                    .clipboard
                    .deadline()
                    .into_iter()
                    .chain(
                        st.terminal
                            .clipboard_export
                            .as_ref()
                            .map(|export| export.deadline),
                    )
                    .min()
            };
            if deadline.is_some_and(|deadline| deadline <= path_std_time::Instant::now()) {
                return Ok(Some(RawEvent::ClipboardDeadline));
            }
            let wait = deadline
                .map(|deadline| deadline.saturating_duration_since(path_std_time::Instant::now()));
            let wait = if self.owns_raw_mode {
                let limit = self.real_reader_wait_limit();
                Some(wait.map_or(limit, |remaining| remaining.min(limit)))
            } else {
                wait
            };
            let received = match wait {
                Some(wait) => self.input_rx.recv_timeout(wait),
                None => self
                    .input_rx
                    .recv()
                    .map_err(|_| RecvTimeoutError::Disconnected),
            };
            let message = match received {
                Ok(message) => message,
                Err(RecvTimeoutError::Timeout) => {
                    continue;
                }
                Err(RecvTimeoutError::Disconnected) => return Ok(None),
            };
            {
                let st = self.handle.lock();
                if let Some(error) = &st.terminal.output_failure {
                    return Err(error.io_error());
                }
                if st.terminal.input_shutdown {
                    return Ok(None);
                }
            }
            self.staged_request.set(false);
            return match message {
                InputMessage::Raw(raw) => Ok(Some(raw)),
                InputMessage::RealRaw(raw) => {
                    finish_real_reader(&self.real_read_in_flight);
                    self.staged_request
                        .set(self.real_reader_handoff.replace(false));
                    Ok(Some(raw))
                }
                InputMessage::Shutdown => {
                    let mut st = self.handle.lock();
                    st.terminal.input_shutdown = true;
                    st.terminal.stop_clipboard_export();
                    Ok(None)
                }
                InputMessage::RefreshCompletion => Ok(Some(RawEvent::CompletionRefresh)),
                InputMessage::RefreshCompletionIfGeneration(generation) => {
                    Ok(Some(RawEvent::CompletionRefreshIfGeneration(generation)))
                }
                InputMessage::RealError(error) => {
                    finish_real_reader(&self.real_read_in_flight);
                    self.real_reader_handoff.set(false);
                    Err(error)
                }
                InputMessage::RealIdle => {
                    finish_real_reader(&self.real_read_in_flight);
                    self.real_reader_handoff.set(false);
                    continue;
                }
            };
        }
    }

    /// Recheck termination promptly if the retained helper no longer reads
    /// input.
    fn real_reader_wait_limit(&self) -> Duration {
        if self.real_reader.borrow().is_some()
            && !self
                .real_read_in_flight
                .load(path_std_sync_atomic::Ordering::Acquire)
        {
            // A result can reach us before the thread exits. Until it does, no
            // replacement can read, and nothing on the channel signals its
            // exit.
            REAL_READER_RETIRE_RETRY
        } else {
            REAL_READER_SLICE
        }
    }

    /// Joins only an already-finished helper; late completion never admits a
    /// competing reader.
    fn retire_finished_real_reader(&self) {
        let mut reader = self.real_reader.borrow_mut();
        if reader.as_ref().is_some_and(JoinHandle::is_finished)
            && reader.take().expect("finished reader").join().is_err()
        {
            let _ = self
                .handle
                .input_tx
                .send(InputMessage::RealError(io::Error::other(
                    "terminal input reader failed",
                )));
        }
    }

    /// Starts one cooperative slice using the same admission path in normal
    /// operation and during handoff.
    fn start_real_reader(&self) {
        self.retire_finished_real_reader();
        if self.real_reader.borrow().is_none() {
            *self.real_reader.borrow_mut() = spawn_real_reader_if_needed(
                &self.real_read_in_flight,
                self.handle.input_tx.clone(),
                read_real_raw_event_slice,
            );
        }
    }

    /// Queues protocol controls to the existing sole output owner, outside
    /// render frames. Waiting for its flush propagates retained terminal
    /// failures.
    fn write_clipboard_control(&self, bytes: &[u8]) -> io::Result<()> {
        if bytes.is_empty() {
            return Ok(());
        }
        {
            let _transaction = self.handle.output_transaction_barrier();
            let mut st = self.handle.lock();
            if st.terminal.external_paused || st.terminal.input_shutdown {
                return Ok(());
            }
            st.terminal.clipboard_control.extend_from_slice(bytes);
        }
        self.handle.redraw_sync();
        if let Some(error) = &self.handle.lock().terminal.output_failure {
            return Err(error.io_error());
        }
        Ok(())
    }

    /// Applies only complete content; incomplete acquisition never reaches
    /// upload.
    fn apply_clipboard_effects(
        &self,
        effects: clipboard_paste::Effects,
    ) -> io::Result<Option<Event>> {
        self.write_clipboard_control(&effects.output)?;
        if let Some(notice) = effects.notice {
            return Ok(Some(Event::Notice(notice)));
        }
        match effects.content {
            Some(PasteContent::Text(text)) => Ok(self.apply_text_paste(text.to_string())),
            Some(
                content @ (PasteContent::Png(_)
                | PasteContent::Files(_)
                | PasteContent::Opaque { .. }),
            ) => {
                let mut st = self.handle.lock();
                if st.editor.pending_paste.is_some() {
                    return Ok(Some(Event::Notice("Paste busy; draft unchanged.".into())));
                }
                st.editor.next_paste_id += 1;
                let id = st.editor.next_paste_id;
                st.editor.pending_paste = Some(pending_paste::PendingPaste {
                    id,
                    content: content.clone(),
                    failed: false,
                });
                drop(st);
                self.handle.redraw();
                Ok(Some(paste_upload_event(id, content)))
            }
            None => Ok(None),
        }
    }

    /// Inserts one normalized text paste atomically or freezes it for upload.
    /// Both legacy2004 and completed5522 text use this same threshold path.
    fn apply_text_paste(&self, text: String) -> Option<Event> {
        tracing::trace!(
            target: "tau_cli_term_raw::frontend_progress",
            paste_bytes = text.len(),
            "complete text paste received"
        );
        if text.is_empty() {
            self.handle.redraw();
            return None;
        }
        let text = normalize_paste_text(text);
        {
            let mut st = self.handle.lock();
            if st.editor.pending_paste.is_some() || st.editor.clipboard.busy() {
                return Some(Event::Notice(
                    "Paste busy; wait or press Ctrl-C to discard it before pasting again.".into(),
                ));
            }
            let upload = st
                .editor
                .paste_upload_threshold
                .is_some_and(|limit| text.len() >= limit);
            if upload && st.editor.is_sensitive_paste(&text) {
                return Some(Event::Notice(
                    "Large paste blocked for a sensitive command; draft unchanged.".into(),
                ));
            }
            st.editor.ctrl_c_cancel_armed = false;
            if upload {
                st.editor.next_paste_id += 1;
                let id = st.editor.next_paste_id;
                let text: Arc<str> = text.into();
                st.editor.pending_paste = Some(pending_paste::PendingPaste {
                    id,
                    content: PasteContent::Text(text.clone()),
                    failed: false,
                });
                drop(st);
                self.handle.redraw();
                return Some(Event::PasteUpload { id, text });
            }
            st.editor.revision = st.editor.revision.wrapping_add(1);
            st.advance_completion_generation();
            st.record_undo();
            let cursor = st.editor.cursor;
            st.editor.buffer.insert_str(cursor, &text);
            st.write_after_insertion(cursor + text.len());
            st.finish_buffer_edit();
            tracing::trace!(
                target: "tau_cli_term_raw::frontend_progress",
                editor_revision = st.editor.revision,
                redraw_suppression = st.terminal.redraw_suppression,
                "text paste inserted; completion refresh started"
            );
        }
        self.refresh_completion();
        self.handle.redraw();
        tracing::trace!(
            target: "tau_cli_term_raw::frontend_progress",
            "text paste completion refreshed and redraw requested"
        );
        Some(Event::BufferChanged)
    }

    /// Plugs in (or replaces) the completion source. Pass `None` to
    /// disable completion entirely. Closes the menu if currently open.
    pub fn set_completion_source(&mut self, source: Option<Box<dyn CompletionSource>>) {
        self.completion_source = source;
        let mut st = self.handle.lock();
        st.editor.completion = None;
    }

    /// Configures key bindings surfaced as [`Event::Binding`].
    ///
    /// Supported key spellings include `Tab`, `BackTab`, `Shift-Tab`, `Enter`,
    /// `Esc`, arrow/navigation/editing keys, `C-Enter`, `C-Up`, `C-Down`, and
    /// `C-<letter>`, and canonical `M-<ascii-character>` for exact Alt-only
    /// character events. Control letters are case-sensitive:
    /// `C-b` and shifted `C-B` may have different actions when the terminal
    /// reports Shift.
    pub fn set_bindings(&mut self, bindings: impl IntoIterator<Item = (String, String)>) {
        self.bindings = bindings
            .into_iter()
            .filter_map(|(raw_key, action)| {
                let parsed = parse_key_binding(&raw_key);
                tracing::trace!(
                    target: "tau_cli_term_raw::input",
                    raw_key,
                    ?parsed,
                    action,
                    "configured prompt binding"
                );
                parsed.map(|key| (key, action))
            })
            .collect();
    }

    /// Appends previously submitted prompts to the input history.
    ///
    /// Intended for startup seeding from persistent history. Empty
    /// prompts are ignored, and the active edit buffer is left intact.
    pub fn seed_input_history(&mut self, history: impl IntoIterator<Item = String>) {
        let mut st = self.handle.lock();
        st.editor.input_history.extend(
            history
                .into_iter()
                .filter(|buffer| !buffer.is_empty())
                .map(PromptDraft::submitted),
        );
        st.limit_input_history();
        st.editor.history_nav = None;
        st.editor.last_submitted_input_retained = false;
    }

    /// Replaces the most recently submitted input-history entry and any
    /// recalled source entry that the submission edited.
    ///
    /// Higher layers use this after canonicalizing prompt syntax that the raw
    /// editor intentionally does not interpret.
    pub fn replace_last_submitted_input(&mut self, text: String) {
        let mut st = self.handle.lock();
        let recalled_source = st.editor.last_submitted_recalled_source;
        if let Some(index) = recalled_source
            && let Some(source) = st.editor.input_history.get_mut(index)
        {
            *source = PromptDraft::submitted(text.clone());
        }
        if st.editor.last_submitted_input_retained {
            if let Some(last) = st.editor.input_history.last_mut() {
                *last = PromptDraft::submitted(text.clone());
            }
        } else if !text.is_empty() {
            st.editor
                .input_history
                .push(PromptDraft::submitted(text.clone()));
        }
        if !self.defer_submitted_input_history_limit {
            st.limit_input_history();
        }
        st.editor.last_submitted_input_retained = st
            .editor
            .input_history
            .last()
            .is_some_and(|draft| draft.buffer == text);
        st.editor.history_nav = None;
        st.editor.completion = None;
    }

    /// Re-evaluates the completion source against the current buffer
    /// and updates the menu state accordingly. Called from buffer
    /// mutation paths (typing, paste, backspace, kill-line, etc.).
    /// Treats every mutation as committing any prior preview: the
    /// new buffer/cursor become the menu's `original_*` so a later
    /// Esc returns here, not to a stale earlier state.
    fn refresh_completion(&self) {
        let Some(source) = self.completion_source.as_deref() else {
            return;
        };
        let (buffer, cursor, generation) = {
            let st = self.handle.lock();
            if !st.editor.completions_enabled() {
                return;
            }
            (
                st.editor.buffer.clone(),
                st.editor.cursor,
                st.editor.completion_generation,
            )
        };
        let candidates = source
            .candidates(&buffer, cursor)
            .into_iter()
            .filter(|candidate| {
                candidate.cursor
                    == clamp_cursor_to_grapheme_boundary(&candidate.replacement, candidate.cursor)
                    && candidate.acceptance.as_ref().is_none_or(|acceptance| {
                        acceptance.cursor
                            == clamp_cursor_to_grapheme_boundary(
                                &acceptance.replacement,
                                acceptance.cursor,
                            )
                    })
            })
            .collect::<Vec<_>>();
        let mut st = self.handle.lock();
        if st.editor.completion_generation != generation {
            return;
        }
        if candidates.is_empty() {
            st.editor.completion = None;
        } else {
            st.editor.completion = Some(CompletionMenu {
                source_generation: generation,
                candidates,
                selected: None,
                original_buffer: buffer,
                original_cursor: cursor,
            });
        }
    }

    /// Releases the terminal for an external program (e.g. `$EDITOR`):
    /// disables raw mode + bracketed paste, restores the user-configured
    /// cursor shape, and clears the screen so the editor starts on a clean
    /// canvas.
    ///
    /// Retires the sole cooperative input helper before releasing raw mode.
    /// After native clipboard admission, requires a complete fresh metadata
    /// fence with mode disabled. A two-second decision budget cancels unsafe
    /// handoffs; it is not hard cancellation of terminal I/O syscalls.
    ///
    /// # Errors
    ///
    /// Returns terminal I/O errors from releasing raw-mode features or clearing
    /// the screen. A failed boundary leaves Tau interactive, preserves ordinary
    /// queued keys, and keeps native clipboard mode disabled for explicit
    /// retry.
    pub fn pause_for_external(&self) -> io::Result<()> {
        if self.staged_request.get() {
            return Err(io::Error::other(
                "foreground request received during handoff was blocked; retry explicitly",
            ));
        }
        if !self.owns_raw_mode {
            return Ok(());
        }
        self.pause_for_external_with_release(|| {
            let mut stdout = io::stdout();
            self.release_program_status(&mut stdout)?;
            write_external_pause_features(&mut stdout, self.terminal_options)?;
            terminal::disable_raw_mode()?;
            crossterm::execute!(
                io::stdout(),
                crossterm::style::ResetColor,
                crossterm::cursor::MoveTo(0, 0),
                crossterm::terminal::Clear(crossterm::terminal::ClearType::All)
            )?;
            Ok(())
        })
    }

    /// Prepares normal interactive exit without clearing the visible
    /// transcript. The sole input owner remains parked; shutdown may still
    /// finish its final render and place the cursor below Tau's content.
    pub fn prepare_interactive_exit(&self) -> io::Result<()> {
        if self.staged_request.get() {
            return Err(io::Error::other(
                "quit request received during handoff was blocked; retry explicitly",
            ));
        }
        self.pause_for_external_with_release(|| {
            if self.owns_raw_mode {
                let mut stdout = io::stdout();
                self.release_program_status(&mut stdout)?;
                write_external_pause_features(&mut stdout, self.terminal_options)?;
                terminal::disable_raw_mode()?;
            }
            Ok(())
        })?;
        self.handle.lock().terminal.exit_prepared = true;
        Ok(())
    }

    /// Distinguishes a preserved old request from an explicit post-failure
    /// action, including deliberately unsafe force exits.
    pub fn handoff_request_is_deferred(&self) -> bool {
        self.staged_request.get()
    }

    /// Reports forced attachment shutdown separately from user Ctrl-D.
    pub fn input_shutdown_requested(&self) -> bool {
        self.handle.lock().terminal.input_shutdown
    }

    fn pause_for_external_with_release(
        &self,
        release_terminal: impl FnOnce() -> io::Result<()>,
    ) -> io::Result<()> {
        let export_notice = {
            let mut st = self.handle.lock();
            st.terminal.external_paused = true;
            st.terminal.exit_prepared = false;
            st.editor.clipboard.reset();
            st.terminal.clipboard_control.clear();
            st.terminal.stop_clipboard_export()
        };
        if let Some(notice) = export_notice {
            self.handle.export_notice(notice);
        }
        // Wait until any redraw frame that already passed the paused-state
        // check has finished writing before releasing the terminal to an
        // external program.
        self.handle.redraw_sync();
        {
            // Failure wakes redraw waiters too. Keep Drop cleanup enabled,
            // but never authorize the callback or a session shutdown.
            let mut st = self.handle.lock();
            if let Some(error) = st
                .terminal
                .output_failure
                .as_ref()
                .map(OutputFailure::io_error)
            {
                st.terminal.external_paused = false;
                return Err(error);
            }
        }

        if self.owns_raw_mode
            && let Err(error) = self.quiesce_input()
        {
            // A reader that outlives the budget retains input ownership,
            // but its clipboard producer must still be told to stop.
            let _ = io::stdout().write_all(b"\x1b[?5522l");
            let _ = io::stdout().flush();
            let mut st = self.handle.lock();
            st.terminal.external_paused = false;
            st.terminal.invalidate_screen = true;
            drop(st);
            self.handle.redraw();
            return Err(io::Error::other(format!(
                "terminal handoff cancelled: {error}; draft and keys retained; retry explicitly"
            )));
        }
        if let Err(error) = release_terminal() {
            let _ = self.resume_after_external();
            return Err(error);
        }
        Ok(())
    }

    /// Writes the final status after the redraw writer has parked.
    fn release_program_status(&self, writer: &mut impl Write) -> io::Result<()> {
        let reset = self.handle.lock().terminal.program_status.release();
        if let Some(reset) = reset {
            writer.write_all(reset.sequence())?;
            writer.flush()?;
        }
        Ok(())
    }

    /// Drains through one admitted helper at a time. Helpers perform poll on
    /// behalf of the UI so an unfinished parser frame cannot trap the decision
    /// thread inside crossterm's inner Unix read loop.
    fn quiesce_input(&self) -> io::Result<()> {
        let deadline = path_std_time::Instant::now() + HANDOFF_DECISION_BUDGET;
        self.quiesce_input_with(deadline, |request| {
            let mut stdout = io::stdout();
            stdout.write_all(request)?;
            stdout.flush()
        })
    }

    /// Injectable output/deadline seam exercises ownership without a TTY.
    fn quiesce_input_with(
        &self,
        deadline: path_std_time::Instant,
        write: impl FnOnce(&[u8]) -> io::Result<()>,
    ) -> io::Result<()> {
        let fence = self.handle.lock().editor.clipboard.begin_handoff();
        // Do not admit a new helper until the existing one has returned and
        // terminated. A timeout leaves its handle and admission marker intact.
        // The handle can outlive its consumed result, or be joined while
        // the result is still queued. Only an outstanding read can be late.
        self.real_reader_handoff.set(
            self.real_read_in_flight
                .load(path_std_sync_atomic::Ordering::Acquire),
        );
        self.drain_reader_until(deadline, None)?;
        let reset = self.accessibility_reset();
        if !reset.is_empty() || fence.is_some() {
            let mut request = reset.to_vec();
            if let Some(fence) = &fence {
                request.extend_from_slice(&fence.request());
            }
            write(&request)?;
            if !reset.is_empty() {
                self.record_accessibility_reset();
            }
        }
        if let Some(mut fence) = fence {
            loop {
                if path_std_time::Instant::now() >= deadline {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "clipboard fence timed out",
                    ));
                }
                self.start_real_reader();
                self.real_reader_handoff.set(true);
                if self.drain_reader_until(deadline, Some(&mut fence))? {
                    break;
                }
            }
        }
        self.drain_accessibility(deadline)?;
        self.handle.lock().editor.clipboard.finish_handoff();
        Ok(())
    }

    fn accessibility_reset(&self) -> &'static [u8] {
        self.handle
            .lock()
            .terminal
            .accessibility
            .as_mut()
            .map_or(&[][..], |session| session.reset_request())
    }

    // Only retire the session after successful output. If a handoff
    // write fails, the next attempt must send the reset again.
    fn record_accessibility_reset(&self) {
        if let Some(session) = self.handle.lock().terminal.accessibility.as_mut() {
            session.stopped();
        }
    }

    /// OSC 508 §6.6 allows a one-second timeout. Preserve ordinary keys
    /// and retain the stricter helper termination and clipboard boundaries.
    fn drain_accessibility(&self, deadline: path_std_time::Instant) -> io::Result<()> {
        while self
            .handle
            .lock()
            .terminal
            .accessibility
            .as_ref()
            .is_some_and(|session| session.draining())
        {
            self.start_real_reader();
            self.real_reader_handoff.set(true);
            self.drain_reader_until(deadline, None)?;
        }
        Ok(())
    }

    /// Consumes a helper's result and proves its termination without an
    /// unbounded join. Local wakeups do not transfer stdin ownership.
    fn drain_reader_until(
        &self,
        deadline: path_std_time::Instant,
        mut fence: Option<&mut clipboard_fence::ClipboardFence>,
    ) -> io::Result<bool> {
        let mut proved = false;
        loop {
            self.retire_finished_real_reader();
            let now = path_std_time::Instant::now();
            if deadline <= now {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "input reader did not retire within the handoff budget",
                ));
            }
            if self.real_reader.borrow().is_none()
                && !self
                    .real_read_in_flight
                    .load(path_std_sync_atomic::Ordering::Acquire)
            {
                return Ok(proved);
            }
            match self
                .input_rx
                .recv_timeout((deadline - now).min(Duration::from_millis(5)))
            {
                Ok(InputMessage::RealRaw(raw)) => {
                    finish_real_reader(&self.real_read_in_flight);
                    self.real_reader_handoff.set(false);
                    proved |= self.stage_handoff_input(raw, fence.as_deref_mut())?;
                }
                Ok(InputMessage::Raw(raw)) => {
                    proved |= self.stage_handoff_input(raw, fence.as_deref_mut())?;
                }
                Ok(InputMessage::RealIdle) => {
                    finish_real_reader(&self.real_read_in_flight);
                    self.real_reader_handoff.set(false);
                }
                Ok(InputMessage::RealError(error)) => {
                    finish_real_reader(&self.real_read_in_flight);
                    self.real_reader_handoff.set(false);
                    return Err(error);
                }
                Ok(InputMessage::RefreshCompletion) => {
                    self.stage_handoff_input(RawEvent::CompletionRefresh, None)?;
                }
                Ok(InputMessage::RefreshCompletionIfGeneration(generation)) => {
                    self.stage_handoff_input(
                        RawEvent::CompletionRefreshIfGeneration(generation),
                        None,
                    )?;
                }
                Ok(InputMessage::Shutdown) | Err(RecvTimeoutError::Disconnected) => {
                    self.handle.lock().terminal.input_shutdown = true;
                    return Err(io::Error::new(
                        io::ErrorKind::BrokenPipe,
                        "terminal input stopped",
                    ));
                }
                Err(RecvTimeoutError::Timeout) => {}
            }
        }
    }

    /// Protocol controls stay private; ordinary events resume in FIFO order.
    /// Include the event that crosses the cap rather than dropping its keys.
    fn stage_handoff_input(
        &self,
        raw: RawEvent,
        fence: Option<&mut clipboard_fence::ClipboardFence>,
    ) -> io::Result<bool> {
        match raw {
            RawEvent::Osc(body) => fence
                .map_or(Ok(false), |fence| fence.receive(&body))
                .map_err(io::Error::other),
            RawEvent::PrimaryDeviceAttributes => {
                if let Some(session) = self.handle.lock().terminal.accessibility.as_mut() {
                    session.receive(&raw);
                }
                Ok(false)
            }
            RawEvent::AccessibilityMode(_)
            | RawEvent::Accessibility(_)
            | RawEvent::ClipboardModeReport(_)
            | RawEvent::ClipboardDeadline => Ok(false),
            raw => {
                let mut staged = self.staged_input.borrow_mut();
                staged.push_back(raw);
                let bytes: usize = staged
                    .iter()
                    .map(|event| match event {
                        RawEvent::Paste(text) | RawEvent::PreserveRecalledPrompt(text) => {
                            text.len()
                        }
                        _ => std::mem::size_of::<RawEvent>(),
                    })
                    .sum();
                if HANDOFF_INPUT_MAX_EVENTS < staged.len() || HANDOFF_INPUT_MAX_BYTES < bytes {
                    return Err(io::Error::other("handoff input staging limit reached"));
                }
                Ok(false)
            }
        }
    }

    /// Re-acquires raw mode + bracketed paste after an external
    /// program. Marks the redraw thread's `Screen` cache stale so the
    /// next render repaints from scratch; without this, the cache
    /// would diff against what we *thought* was on screen and skip
    /// drawing anything since the editor exited.
    ///
    /// # Errors
    ///
    /// Returns terminal I/O errors from re-enabling raw-mode features or
    /// clearing the screen. Even on failure, the redraw pause is cleared, the
    /// tracked terminal size is refreshed, and the next frame is invalidated.
    pub fn resume_after_external(&self) -> io::Result<()> {
        if !self.owns_raw_mode {
            self.finish_external_resume();
            return Ok(());
        }
        let result = (|| -> io::Result<()> {
            terminal::enable_raw_mode()?;
            let mut stdout = io::stdout();
            let cursor_shape = self.handle.lock().prompt_cursor_shape();
            write_external_resume_features(&mut stdout, cursor_shape, self.terminal_options)?;
            crossterm::execute!(
                io::stdout(),
                crossterm::terminal::Clear(crossterm::terminal::ClearType::All),
                crossterm::cursor::MoveTo(0, 0)
            )?;
            Ok(())
        })();
        self.finish_external_resume();
        result
    }

    fn finish_external_resume(&self) {
        let (width, height) = term_size();
        {
            let mut st = self.handle.lock();
            st.terminal.width = width;
            st.terminal.height = height;
            st.ensure_input_cursor_visible();
            st.terminal.external_paused = false;
            st.terminal.exit_prepared = false;
            if let Some(session) = st.terminal.accessibility.as_mut() {
                session.resume();
            }
            st.editor.clipboard.probe(path_std_time::Instant::now());
            st.terminal.invalidate_screen = true;
        }
        self.handle.redraw();
    }

    /// Programmatically inserts a newline into the prompt.
    ///
    /// This is the same editing operation as unbound `Enter`,
    /// `Shift-Enter`, or `Alt-Enter`.
    pub fn trigger_insert_newline(&self) -> Event {
        self.insert_newline()
    }

    /// Programmatically submits the prompt or accepts a completion preview.
    ///
    /// This is the same operation as unbound `Ctrl-Enter`: if a
    /// completion candidate is previewed, it is accepted without
    /// submitting; otherwise the current prompt is submitted.
    pub fn trigger_submit_or_accept_completion(&self) -> Event {
        self.submit_or_accept_completion(PromptSubmission::Submit)
    }

    /// Queue the prompt without interrupting work, or accept a completion
    /// preview.
    pub fn trigger_queue_or_accept_completion(&self) -> Event {
        self.submit_or_accept_completion(PromptSubmission::Queue)
    }

    /// Programmatically closes any open completion menu.
    ///
    /// Returns `true` when a menu was open and got dismissed. If the
    /// selected completion had previewed text in the input buffer, the
    /// buffer is restored to the text that opened the menu.
    pub fn dismiss_completion_menu(&self) -> bool {
        let mut st = self.handle.lock();
        st.dismiss_completion()
    }

    /// Programmatically triggers a history step (the same operation
    /// `Up`/`Down` and `Ctrl-K`/`Ctrl-J` perform). Closes any open
    /// completion menu first so callers don't have to coordinate with
    /// the input loop.
    pub fn trigger_history_step(&self, delta: isize) {
        let mut st = self.handle.lock();
        st.editor.completion = None;
        st.step_history(delta);
    }

    /// Programmatically triggers prompt undo.
    pub fn trigger_undo(&self) -> bool {
        let mut st = self.handle.lock();
        st.editor.completion = None;
        st.undo()
    }

    /// Programmatically triggers prompt redo.
    pub fn trigger_redo(&self) -> bool {
        let mut st = self.handle.lock();
        st.editor.completion = None;
        st.redo()
    }

    fn step_history_event(&self, delta: isize) -> io::Result<Option<Event>> {
        self.trigger_history_step(delta);
        Ok(Some(Event::BufferChanged))
    }

    /// Resolve proven non-edits under the revision lock. An empty cursor
    /// motion must be consumed here: forwarding it could move the cursor in
    /// a draft restored between this check and named-action dispatch.
    fn revision_neutral_key(&self, st: &mut SharedState, key: KeyEvent) -> Option<Option<Event>> {
        let editor = &st.editor;
        if editor.completion.is_some() || !editor.completions_enabled() {
            return None;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let action = self.binding_action(&key_binding_for_event(key, ctrl));
        let motion = match action {
            Some(name) => matches!(
                name,
                "cursor-left" | "cursor-right" | "cursor-start" | "cursor-end"
            ),
            None => matches!(
                key.code,
                KeyCode::Left | KeyCode::Right | KeyCode::Home | KeyCode::End
            ),
        };
        let event = if motion && editor.buffer.is_empty() && editor.cursor == 0 {
            // Unlike named cursor actions, raw Home/End always reset the
            // sticky column carried over from history, even at the boundary.
            if action.is_none() && matches!(key.code, KeyCode::Home | KeyCode::End) {
                st.write_cursor(0);
            }
            None
        } else if let Some(name) = action
            && editor.display_actions.contains(&name)
        {
            Some(Event::Binding(name.to_owned()))
        } else {
            return None;
        };
        Some(event)
    }

    fn binding_action(&self, binding: &Option<KeyBinding>) -> Option<&str> {
        binding
            .as_ref()
            .and_then(|key| self.bindings.get(key))
            .map(String::as_str)
    }

    /// Handles keys that belong to an open completion menu before any
    /// configurable binding can match them. Returns `None` when no completion
    /// action applies, letting normal key handling continue.
    fn handle_completion_key(
        &self,
        key: KeyEvent,
        ctrl: bool,
        shift: bool,
        alt: bool,
    ) -> Option<Event> {
        match key.code {
            KeyCode::Tab => {
                let mut st = self.handle.lock();
                st.cycle_completion(1).then_some(Event::BufferChanged)
            }
            KeyCode::BackTab | KeyCode::Up => {
                let mut st = self.handle.lock();
                st.cycle_completion(-1).then_some(Event::BufferChanged)
            }
            KeyCode::Down => {
                let mut st = self.handle.lock();
                st.cycle_completion(1).then_some(Event::BufferChanged)
            }
            KeyCode::Esc => {
                let mut st = self.handle.lock();
                st.dismiss_completion().then_some(Event::BufferChanged)
            }
            KeyCode::Enter if ctrl || (!shift && !alt) => self.accept_completion_event(),
            _ => None,
        }
    }

    /// Retire the previous token range before releasing the editor lock.
    fn finish_motion(&self, mut st: SharedStateGuard<'_>) {
        st.editor.completion = None;
        st.advance_completion_generation();
        drop(st);
        self.refresh_completion();
    }

    fn horizontal_motion(&self, code: KeyCode, raw: bool) -> Option<Event> {
        let mut st = self.handle.lock();
        let restored = st.restore_preview();
        let cursor = st.editor.cursor;
        let buffer = &st.editor.buffer;
        let next = match code {
            KeyCode::Left if 0 < cursor => prev_char_boundary(buffer, cursor),
            KeyCode::Right if cursor < buffer.len() => next_char_boundary(buffer, cursor),
            KeyCode::Home => 0,
            KeyCode::End => buffer.len(),
            _ => cursor,
        };
        // Raw Home/End reset the sticky column even at the boundary.
        if next != cursor || (raw && matches!(code, KeyCode::Home | KeyCode::End)) {
            st.write_cursor(next);
        }
        if next == cursor && !restored {
            return None;
        }
        self.finish_motion(st);
        if restored || !raw {
            Some(Event::BufferChanged)
        } else {
            self.completion_source
                .is_some()
                .then_some(Event::CompletionRefresh)
        }
    }

    fn delete_backward(&self) -> bool {
        let changed = {
            let mut st = self.handle.lock();
            if st.editor.cursor == 0 {
                return false;
            }
            st.record_undo();
            let prev = prev_char_boundary(&st.editor.buffer, st.editor.cursor);
            let cursor = st.editor.cursor;
            st.editor.buffer.drain(prev..cursor);
            st.write_cursor(prev);
            st.finish_buffer_edit();
            true
        };
        self.refresh_completion();
        changed
    }

    fn delete_forward(&self) -> bool {
        let changed = {
            let mut st = self.handle.lock();
            if st.editor.buffer.len() <= st.editor.cursor {
                return false;
            }
            st.record_undo();
            let cursor = st.editor.cursor;
            let next = next_char_boundary(&st.editor.buffer, cursor);
            st.editor.buffer.drain(cursor..next);
            st.write_cursor(cursor);
            st.finish_buffer_edit();
            true
        };
        self.refresh_completion();
        changed
    }

    fn clear_prompt(&self) -> bool {
        let changed = {
            let mut st = self.handle.lock();
            if st.editor.buffer.is_empty() {
                return false;
            }
            st.editor.ctrl_c_cancel_armed = false;
            st.record_undo();
            st.editor.buffer.clear();
            let abandoned_history_nav = st.editor.history_nav.take().is_some();
            st.editor.completion = None;
            st.write_cursor(0);
            if abandoned_history_nav {
                st.limit_input_history();
            }
            true
        };
        self.refresh_completion();
        changed
    }

    fn clear_or_cancel_prompt(&self) -> Event {
        let mut st = self.handle.lock();
        if st.editor.buffer.is_empty() {
            if st.editor.ctrl_c_cancel_armed {
                st.editor.ctrl_c_cancel_armed = false;
                return Event::CancelPrompt;
            }
            st.editor.ctrl_c_cancel_armed = true;
            return Event::Notice(
                "Press Ctrl-C again to cancel the current response; use Ctrl-D to exit".to_owned(),
            );
        }
        st.editor.ctrl_c_cancel_armed = false;
        st.record_undo();
        st.editor.buffer.clear();
        let abandoned_history_nav = st.editor.history_nav.take().is_some();
        st.editor.completion = None;
        st.write_cursor(0);
        if abandoned_history_nav {
            st.limit_input_history();
        }
        drop(st);
        self.refresh_completion();
        Event::BufferChanged
    }

    fn kill_to_start(&self) -> bool {
        let changed = {
            let mut st = self.handle.lock();
            if st.editor.cursor == 0 {
                return false;
            }
            st.record_undo();
            let cursor = st.editor.cursor;
            st.editor.buffer.drain(..cursor);
            st.write_cursor(0);
            st.finish_buffer_edit();
            true
        };
        self.refresh_completion();
        changed
    }

    fn kill_word_left(&self) -> bool {
        let changed = {
            let mut st = self.handle.lock();
            if st.editor.cursor == 0 {
                return false;
            }
            let new_end = word_left_boundary(&st.editor.buffer, st.editor.cursor);
            st.record_undo();
            let cursor = st.editor.cursor;
            st.editor.buffer.drain(new_end..cursor);
            st.write_cursor(new_end);
            st.finish_buffer_edit();
            true
        };
        self.refresh_completion();
        changed
    }

    fn move_cursor_vertical_event(&self, delta: isize) -> Option<Event> {
        let mut st = self.handle.lock();
        let restored = st.restore_preview();
        let target_col = st.vertical_target_col();
        if let Some(new_cursor) = move_cursor_vertical(&st, delta, target_col) {
            st.write_cursor_keep_sticky(new_cursor);
        } else if !restored {
            return None;
        }
        self.finish_motion(st);
        Some(Event::BufferChanged)
    }

    fn cycle_or_move_up(&self) -> Option<Event> {
        let mut st = self.handle.lock();
        if st.cycle_completion(-1) {
            return Some(Event::BufferChanged);
        }
        let target_col = st.vertical_target_col();
        if let Some(new_cursor) = move_cursor_vertical(&st, -1, target_col) {
            st.write_cursor_keep_sticky(new_cursor);
            self.finish_motion(st);
            return Some(Event::BufferChanged);
        }
        if st.step_history(-1) {
            return Some(Event::BufferChanged);
        }
        None
    }

    fn cycle_or_move_down(&self) -> Option<Event> {
        let mut st = self.handle.lock();
        if st.cycle_completion(1) {
            return Some(Event::BufferChanged);
        }
        let target_col = st.vertical_target_col();
        if let Some(new_cursor) = move_cursor_vertical(&st, 1, target_col) {
            st.write_cursor_keep_sticky(new_cursor);
            self.finish_motion(st);
            return Some(Event::BufferChanged);
        }
        if st.step_history(1) {
            return Some(Event::BufferChanged);
        }
        None
    }

    fn cycle_completion_event(&self, delta: isize) -> Option<Event> {
        let mut st = self.handle.lock();
        st.cycle_completion(delta).then_some(Event::BufferChanged)
    }

    fn dismiss_completion_event(&self) -> Option<Event> {
        let mut st = self.handle.lock();
        st.dismiss_completion().then_some(Event::BufferChanged)
    }

    fn accept_completion_event(&self) -> Option<Event> {
        let accepted = {
            let mut st = self.handle.lock();
            st.accept_completion()
        };
        if !accepted {
            return None;
        }
        self.refresh_completion();
        Some(Event::CompletionAccept)
    }

    /// Returns true when `action` is handled by [`Self::trigger_named_action`].
    pub fn is_named_action(action: &str) -> bool {
        named_action_handler(action).is_some()
    }

    /// Runs one named raw prompt action, returning the event it produced.
    ///
    /// These action names make built-in editing and prompt UI behaviors
    /// available to the configurable binding layer.
    pub fn trigger_named_action(&self, action: &str) -> Option<Event> {
        let motion = match action {
            "cursor-left" => Some(KeyCode::Left),
            "cursor-right" => Some(KeyCode::Right),
            "cursor-up" | "move-up" => Some(KeyCode::Up),
            "cursor-down" | "move-down" => Some(KeyCode::Down),
            "cursor-start" => Some(KeyCode::Home),
            "cursor-end" => Some(KeyCode::End),
            _ => None,
        };
        if let Some(key) = motion
            && self.modal_cursor(key)
        {
            return None;
        }
        named_action_handler(action).and_then(|handler| handler(self))
    }

    fn backtab_action(&self) -> Option<Event> {
        Some(Event::BackTab)
    }

    fn clear_prompt_action(&self) -> Option<Event> {
        self.clear_prompt().then_some(Event::BufferChanged)
    }

    fn clear_or_cancel_prompt_action(&self) -> Option<Event> {
        Some(self.clear_or_cancel_prompt())
    }

    fn move_cursor_end_action(&self) -> Option<Event> {
        self.horizontal_motion(KeyCode::End, false)
    }

    fn move_cursor_left_action(&self) -> Option<Event> {
        self.horizontal_motion(KeyCode::Left, false)
    }

    fn move_cursor_right_action(&self) -> Option<Event> {
        self.horizontal_motion(KeyCode::Right, false)
    }

    fn move_cursor_start_action(&self) -> Option<Event> {
        self.horizontal_motion(KeyCode::Home, false)
    }

    fn delete_backward_action(&self) -> Option<Event> {
        self.delete_backward().then_some(Event::BufferChanged)
    }

    fn delete_forward_action(&self) -> Option<Event> {
        self.delete_forward().then_some(Event::BufferChanged)
    }

    fn escape_action(&self) -> Option<Event> {
        let mut st = self.handle.lock();
        if st.editor.modal.enabled() && st.dismiss_completion() {
            return Some(Event::BufferChanged);
        }
        if st.editor.modal.escape() {
            st.refresh_modal_prompt_geometry();
            drop(st);
            self.handle.redraw();
            return None;
        }
        Some(Event::Escape)
    }

    fn kill_to_start_action(&self) -> Option<Event> {
        self.kill_to_start().then_some(Event::BufferChanged)
    }

    fn kill_word_left_action(&self) -> Option<Event> {
        self.kill_word_left().then_some(Event::BufferChanged)
    }

    fn move_cursor_down_action(&self) -> Option<Event> {
        self.move_cursor_vertical_event(1)
    }

    fn move_cursor_up_action(&self) -> Option<Event> {
        self.move_cursor_vertical_event(-1)
    }

    fn prompt_eof_action(&self) -> Option<Event> {
        let is_empty = self.handle.lock().editor.buffer.is_empty();
        is_empty.then_some(Event::Eof)
    }

    fn select_completion_next_action(&self) -> Option<Event> {
        self.cycle_completion_event(1)
    }

    fn select_completion_previous_action(&self) -> Option<Event> {
        self.cycle_completion_event(-1)
    }

    fn insert_newline(&self) -> Event {
        {
            let mut st = self.handle.lock();
            st.editor.completion = None;
            st.record_undo();
            let cursor = st.editor.cursor;
            st.editor.buffer.insert(cursor, '\n');
            st.write_after_insertion(cursor + 1);
            st.finish_buffer_edit();
        }
        self.refresh_completion();
        Event::BufferChanged
    }

    fn submit_or_accept_completion(&self, submission: PromptSubmission) -> Event {
        // If a candidate is previewed, accept it but stay on the line.
        // Acceptance can replace preview text, so surface a distinct event.
        if self.accept_completion_event().is_some() {
            return Event::CompletionAccept;
        }
        let started = path_std_time::Instant::now();
        let line = {
            let mut st = self.handle.lock();
            st.editor.completion = None;
            st.editor.last_submitted_recalled_source =
                st.editor.history_nav.as_ref().and_then(|nav| {
                    nav.entries
                        .get(nav.index)
                        .and_then(|entry| entry.source_index)
                });
            st.editor.history_nav = None;
            let line = st.editor.buffer.clone();
            let copy_blocked = st.editor.modal.copy_blocked;
            let history_replacement = if line.is_empty() {
                None
            } else {
                st.editor.submitted_history_replacement()
            };
            st.push_current_as_history_entry(
                history_replacement.as_deref(),
                !self.defer_submitted_input_history_limit,
            );
            // Empty submissions skip history and retain undo by default. A
            // protected draft must not carry those snapshots across the reset.
            if st.editor.modal.copy_blocked {
                st.editor.current_undo.clear();
                st.editor.current_redo.clear();
                st.editor.modal.copy_blocked = false;
            }
            st.editor.modal.reset(0, true);
            st.editor.last_submitted_input_retained =
                st.editor.input_history.last().is_some_and(|draft| {
                    draft.buffer == history_replacement.as_deref().unwrap_or(&line)
                });
            st.editor.last_submission = Some(prompt_editor_state::LastSubmission {
                revision: st.editor.revision,
                copy_blocked,
                history_replacement,
            });
            line
        };
        tracing::trace!(
            target: "tau_cli::prompt_submission",
            stage = "raw_submit_clear",
            prompt_bytes = line.len(),
            stage_us = started.elapsed().as_micros(),
            "content-free prompt submission stage"
        );
        Event::Line(line, submission)
    }

    fn handle_enter_key(&self, ctrl: bool, shift: bool, alt: bool) -> Event {
        if shift || alt {
            // Shift+Enter / Alt+Enter keep their explicit newline affordance.
            // This also keeps newline working when a user binds plain Enter to
            // an action.
            // Shift+Enter only reaches us when the terminal stack emits CSI-u
            // format (e.g. `\e[13;2u`): native kitty protocol, fixterms, or
            // tmux 3.5+ with `extended-keys-format csi-u`. Crossterm does NOT
            // parse the xterm modifyOtherKeys CSI-27 form (`\e[27;2;13~`), so
            // tmux configured with `extended-keys-format xterm` will swallow
            // it. Alt+Enter is the universal fallback because every
            // terminal sends `\e\r` for it regardless of protocol
            // negotiation.
            return self.insert_newline();
        }

        if ctrl {
            self.submit_or_accept_completion(PromptSubmission::Submit)
        } else {
            self.insert_newline()
        }
    }

    fn kill_to_start_raw_event(&self) -> Event {
        {
            let mut st = self.handle.lock();
            st.record_undo();
            let cursor = st.editor.cursor;
            st.editor.buffer.drain(..cursor);
            st.write_cursor(0);
            st.finish_buffer_edit();
        }
        self.refresh_completion();
        Event::BufferChanged
    }

    // Keep Ctrl-C's raw fallback local instead of delegating to
    // `clear_or_cancel_prompt`: this path historically cleared a non-empty
    // prompt without refreshing completions, and callers may observe that exact
    // event/refresh boundary.
    fn handle_ctrl_c_key(&self) -> Event {
        let mut st = self.handle.lock();
        if st.editor.buffer.is_empty() {
            if st.editor.ctrl_c_cancel_armed {
                st.editor.ctrl_c_cancel_armed = false;
                return Event::CancelPrompt;
            }
            st.editor.ctrl_c_cancel_armed = true;
            return Event::Notice(
                "Press Ctrl-C again to cancel the current response; use Ctrl-D to exit".to_owned(),
            );
        }
        st.editor.ctrl_c_cancel_armed = false;
        st.record_undo();
        st.editor.buffer.clear();
        let abandoned_history_nav = st.editor.history_nav.take().is_some();
        st.editor.completion = None;
        st.write_cursor(0);
        if abandoned_history_nav {
            st.limit_input_history();
        }
        Event::BufferChanged
    }

    fn handle_control_char_key(&self, ch: char) -> io::Result<Option<Event>> {
        match ch {
            'd' => {
                let is_empty = self
                    .state
                    .lock()
                    .expect("term state mutex poisoned")
                    .editor
                    .buffer
                    .is_empty();
                Ok(is_empty.then_some(Event::Eof))
            }
            'c' => Ok(Some(self.handle_ctrl_c_key())),
            'u' => Ok(Some(self.kill_to_start_raw_event())),
            'w' => Ok(self.kill_word_left().then_some(Event::BufferChanged)),
            'a' => Ok(self.horizontal_motion(KeyCode::Home, true)),
            'e' => Ok(self.horizontal_motion(KeyCode::End, true)),
            'o' | 'g' => Ok(Some(Event::ExternalEditor)),
            'j' => self.step_history_event(1),
            'k' => self.step_history_event(-1),
            _ => Ok(None),
        }
    }

    fn insert_char_event(&self, ch: char) -> Event {
        {
            let mut st = self.handle.lock();
            st.record_undo();
            let cursor = st.editor.cursor;
            st.editor.buffer.insert(cursor, ch);
            st.write_after_insertion(cursor + ch.len_utf8());
            st.finish_buffer_edit();
        }
        self.refresh_completion();
        Event::BufferChanged
    }

    fn handle_plain_edit_key(&self, code: KeyCode) -> Option<Event> {
        match code {
            KeyCode::Backspace => self.delete_backward().then_some(Event::BufferChanged),
            KeyCode::Delete => self.delete_forward().then_some(Event::BufferChanged),
            _ => None,
        }
    }

    fn handle_vertical_key(&self, code: KeyCode, ctrl: bool) -> io::Result<Option<Event>> {
        match (code, ctrl) {
            (KeyCode::Up, true) => self.step_history_event(-1),
            (KeyCode::Down, true) => self.step_history_event(1),
            (KeyCode::Up, false) => Ok(self.cycle_or_move_up()),
            (KeyCode::Down, false) => Ok(self.cycle_or_move_down()),
            _ => Ok(None),
        }
    }

    fn handle_unbound_key(
        &self,
        key: KeyEvent,
        ctrl: bool,
        shift: bool,
        alt: bool,
    ) -> io::Result<Option<Event>> {
        match key.code {
            KeyCode::Enter => Ok(Some(self.handle_enter_key(ctrl, shift, alt))),
            KeyCode::Char(ch) if ctrl => self.handle_control_char_key(ch),
            KeyCode::Char(ch) => Ok(Some(self.insert_char_event(ch))),
            KeyCode::Backspace | KeyCode::Delete => Ok(self.handle_plain_edit_key(key.code)),
            KeyCode::Left | KeyCode::Right | KeyCode::Home | KeyCode::End => {
                Ok(self.horizontal_motion(key.code, true))
            }
            KeyCode::Up | KeyCode::Down => self.handle_vertical_key(key.code, ctrl),
            KeyCode::BackTab => Ok(Some(Event::BackTab)),
            KeyCode::Esc => Ok(self.escape_action()),
            _ => Ok(None),
        }
    }

    fn handle_key(&self, key: KeyEvent) -> io::Result<Option<Event>> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let binding = key_binding_for_event(key, ctrl);
        tracing::trace!(
            target: "tau_cli_term_raw::input",
            ?key,
            ctrl,
            shift,
            alt,
            ?binding,
            binding_count = self.bindings.len(),
            "handling key event"
        );

        if let Some(event) = self.handle_completion_key(key, ctrl, shift, alt) {
            return Ok(Some(event));
        }

        if let Some(action) = self.binding_action(&binding) {
            tracing::trace!(
                target: "tau_cli_term_raw::input",
                ?binding,
                action,
                "matched configured binding"
            );
            return Ok(Some(Event::Binding(action.to_owned())));
        }

        if !ctrl && let Some(event) = self.modal_key(key.code, alt) {
            return Ok(event);
        }
        self.handle_unbound_key(key, ctrl, shift, alt)
    }
}

impl Term {
    /// Signals the redraw thread to do one final render, reposition
    /// the cursor below all content, and exit. Blocks until complete.
    fn shutdown(&mut self) {
        // Set the flag first, then notify — the redraw thread checks
        // the flag before blocking on recv, so it will see it on the
        // next iteration.
        {
            let mut st = self.handle.lock();
            st.terminal.shutdown = true;
            st.terminal.stop_clipboard_export();
            st.editor.clipboard.reset();
        }
        self.handle.release_redraw_notification();

        if let Some(handle) = self.redraw_thread.take() {
            let _ = handle.join();
        }
    }
}

fn word_left_boundary(buffer: &str, cursor: usize) -> usize {
    let before_cursor = &buffer[..cursor];
    let trimmed_end = before_cursor.trim_end_matches(char::is_whitespace).len();
    before_cursor[..trimmed_end]
        .char_indices()
        .rev()
        .find_map(|(index, ch)| ch.is_whitespace().then_some(index + ch.len_utf8()))
        .unwrap_or(0)
}

/// Preserves the existing text event while keeping PNG source explicitly typed.
fn paste_upload_event(id: u64, content: PasteContent) -> Event {
    match content {
        PasteContent::Text(text) => Event::PasteUpload { id, text },
        PasteContent::Png(bytes) => Event::PastePngUpload { id, bytes },
        content @ (PasteContent::Files(_) | PasteContent::Opaque { .. }) => {
            Event::PasteBlobsUpload { id, content }
        }
    }
}

fn read_real_raw_event(
    mut read: impl FnMut() -> io::Result<CtEvent>,
    mut term_size: impl FnMut() -> io::Result<(u16, u16)>,
) -> io::Result<RawEvent> {
    loop {
        let raw = read()?;
        tracing::trace!(
            target: "tau_cli_term_raw::input",
            kind = ?std::mem::discriminant(&raw),
            "terminal raw input event"
        );
        match raw {
            CtEvent::Osc(body) => return Ok(RawEvent::Osc(body)),
            CtEvent::PrimaryDeviceAttributes => return Ok(RawEvent::PrimaryDeviceAttributes),
            CtEvent::Osc508(params) => return Ok(RawEvent::Accessibility(params)),
            CtEvent::ModeReport(report) if report.mode == 2508 => {
                return Ok(RawEvent::AccessibilityMode(matches!(
                    report.status,
                    crossterm::event::ModeStatus::Set | crossterm::event::ModeStatus::Reset
                )));
            }
            CtEvent::ModeReport(report) if report.mode == 5522 => {
                return Ok(RawEvent::ClipboardModeReport(matches!(
                    report.status,
                    crossterm::event::ModeStatus::Set | crossterm::event::ModeStatus::Reset
                )));
            }
            CtEvent::Key(key) => {
                // The kitty protocol surfaces Press/Repeat/Release events; drop
                // Release here so each keystroke fires exactly once downstream.
                if key.kind == KeyEventKind::Release {
                    continue;
                }
                return Ok(RawEvent::Key(key));
            }
            CtEvent::Resize(w, h) => {
                let (actual_w, actual_h) = term_size().unwrap_or((0, 0));
                return Ok(RawEvent::Resize(
                    resample_resize_dimension(w, actual_w),
                    resample_resize_dimension(h, actual_h),
                ));
            }
            CtEvent::FocusGained => return Ok(RawEvent::FocusChanged { focused: true }),
            CtEvent::FocusLost => return Ok(RawEvent::FocusChanged { focused: false }),
            CtEvent::Paste(text) => return Ok(RawEvent::Paste(text)),
            // Mouse events: skip so the caller still observes stdin as
            // "blocking" without unbounded recursion under noisy input.
            _ => {}
        }
    }
}

/// Cooperatively ends one helper after 25ms without a complete event. Poll
/// precedes every filtered read, including mouse and key-release events.
fn read_real_raw_event_slice() -> io::Result<Option<RawEvent>> {
    let deadline = path_std_time::Instant::now() + REAL_READER_SLICE;
    match read_real_raw_event(
        || {
            let remaining = deadline.saturating_duration_since(path_std_time::Instant::now());
            if remaining.is_zero() || !event::poll(remaining)? {
                return Err(io::Error::from(io::ErrorKind::WouldBlock));
            }
            event::read()
        },
        raw_term_size,
    ) {
        Ok(raw) => Ok(Some(raw)),
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => Ok(None),
        Err(error) => Err(error),
    }
}

fn write_external_pause_features(
    writer: &mut impl Write,
    terminal_options: TerminalOptions,
) -> io::Result<()> {
    writer.write_all(b"\x1b[?5522l")?;
    if !terminal_options.mouse {
        crossterm::execute!(writer, DisableMouseCapture)?;
    }
    crossterm::execute!(
        writer,
        PopKeyboardEnhancementFlags,
        crossterm::event::DisableFocusChange,
        crossterm::event::DisableBracketedPaste,
        SetCursorStyle::DefaultUserShape,
    )
}

fn write_external_resume_features(
    writer: &mut impl Write,
    cursor_shape: CursorShape,
    terminal_options: TerminalOptions,
) -> io::Result<()> {
    writer.write_all(b"\x1b[?5522l\x1b[?5522$p")?;
    if !terminal_options.mouse {
        crossterm::execute!(writer, DisableMouseCapture)?;
    }
    crossterm::execute!(
        writer,
        crossterm::event::EnableBracketedPaste,
        crossterm::event::EnableFocusChange,
        PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES),
        cursor_shape.crossterm_style()
    )
}

fn initialize_terminal_features(
    writer: &mut impl Write,
    cursor_shape: CursorShape,
    terminal_options: TerminalOptions,
) -> io::Result<()> {
    if let Err(error) = write_external_resume_features(writer, cursor_shape, terminal_options) {
        // A failed write may have reached the terminal after changing a
        // feature. While Tau still owns this terminal, best-effort cleanup
        // restores the external-program-safe terminal state.
        let _ = write_external_pause_features(writer, terminal_options);
        return Err(error);
    }
    Ok(())
}

impl Drop for Term {
    fn drop(&mut self) {
        self.shutdown();
        if self.should_write_drop_terminal_cleanup() {
            // Abnormal shutdown can bypass prepare_interactive_exit. With
            // the redraw writer joined we own the output stream again.
            let reset = self.accessibility_reset();
            if !reset.is_empty() {
                let _ = io::stdout().write_all(reset);
                let _ = io::stdout().flush();
                self.record_accessibility_reset();
            }
            // As on normal exit, admit slices for at most one second
            // but allow the final reader the remaining budget to retire.
            let deadline = path_std_time::Instant::now() + HANDOFF_DECISION_BUDGET;
            let _ = self.drain_accessibility(deadline);
            // Pair the terminal modes we set in `new`: disable paste/focus,
            // pop the keyboard-protocol push, and return cursor shape to the
            // user's configured default so shells and other programs don't
            // inherit Tau's prompt cursor.
            let _ = write_drop_terminal_cleanup(&mut io::stdout(), self.terminal_options);
            let _ = terminal::disable_raw_mode();
        }
    }
}

impl Term {
    fn should_write_drop_terminal_cleanup(&self) -> bool {
        self.owns_raw_mode && !self.handle.lock().terminal.external_paused
    }
}

fn write_drop_terminal_cleanup(
    writer: &mut impl Write,
    terminal_options: TerminalOptions,
) -> io::Result<()> {
    write_external_pause_features(writer, terminal_options)
}

// --- Rendering helpers ---

#[derive(Clone, Debug, PartialEq, Eq)]
enum LineSource {
    Block {
        id: BlockId,
        debug_id: String,
        wrapped_row: usize,
    },
    Input {
        wrapped_row: usize,
    },
    InputScrollIndicator,
    /// Transient status derived from the editor's active paste upload.
    PasteUpload,
    /// Attachment-local clipboard export status.
    ClipboardExport,
}

/// Lays out blocks referenced by an id list, skipping missing ids
/// and blocks with empty content (so callers can "hide" a block by
/// swapping its content to empty without leaving a blank row).
fn layout_id_list(
    ids: &[BlockId],
    blocks: &HashMap<BlockId, OutputBlock>,
    block_debug_ids: &HashMap<BlockId, String>,
    width: usize,
    out: &mut Vec<CellRow>,
    sources: &mut Vec<LineSource>,
) {
    for id in ids {
        if let Some(block) = blocks.get(id) {
            if block.is_empty() {
                continue;
            }
            let lines = layout_block(&block.materialize(), width);
            append_sources(*id, block_debug_ids, lines.len(), sources);
            out.extend(lines.into_iter().map(CellRow::new));
        }
    }
}

fn append_sources(
    id: BlockId,
    labels: &HashMap<BlockId, String>,
    count: usize,
    sources: &mut Vec<LineSource>,
) {
    let label = labels.get(&id).map_or("<unknown>", String::as_str);
    sources.extend((0..count).map(|wrapped_row| LineSource::Block {
        id,
        debug_id: label.to_owned(),
        wrapped_row,
    }));
}

/// Match nonempty active blocks by position, never by ID alone: snapshots
/// can reuse IDs and blocks can change without moving. A reorder just misses.
fn layout_active(
    layout: &BlockLayoutState,
    width: usize,
    out: &mut Vec<CellRow>,
    sources: &mut Vec<LineSource>,
) {
    let mut cache = layout.active_layout.borrow_mut();
    let mut slot = 0;
    for id in &layout.above_active {
        let Some(block) = layout.blocks.get(id).filter(|block| !block.is_empty()) else {
            continue;
        };
        let block = block.materialize();
        if cache
            .get(slot)
            .is_none_or(|old| old.width != width || old.block != *block)
        {
            let entry = ActiveLayout {
                width,
                rows: layout_block(&block, width)
                    .into_iter()
                    .map(CellRow::new)
                    .collect(),
                block: block.into_owned(),
            };
            if slot == cache.len() {
                cache.push(entry);
            } else {
                cache[slot] = entry;
            }
        }
        let rows = &cache[slot].rows;
        out.extend_from_slice(rows);
        append_sources(*id, &layout.block_debug_ids, rows.len(), sources);
        slot += 1;
    }
    cache.truncate(slot);
}

/// Cached layout for persistent history blocks.
struct HistoryLayoutCache {
    /// Terminal width used to lay out cached entries.
    width: usize,
    /// Shared-state history generation represented by this cache.
    generation: TerminalHistoryGeneration,
    /// Generation represented before the most recent refresh.
    previous_generation: TerminalHistoryGeneration,
    /// Rendered line where an append-only refresh began.
    appended_from_line: Option<usize>,
    /// Absolute index of the first completely cached entry. A partial
    /// predecessor can still occupy the rows before entry_line_offsets[0].
    first_entry: usize,
    /// Start line for each cached history entry plus one final end offset.
    entry_line_offsets: Vec<usize>,
    /// Rendered persistent-history lines.
    lines: Vec<CellRow>,
    /// Source metadata parallel to `lines`.
    sources: Vec<LineSource>,
}

impl Default for HistoryLayoutCache {
    fn default() -> Self {
        Self {
            width: 0,
            generation: TerminalHistoryGeneration::default(),
            previous_generation: TerminalHistoryGeneration::default(),
            appended_from_line: None,
            first_entry: 0,
            entry_line_offsets: vec![0],
            lines: Vec::new(),
            sources: Vec::new(),
        }
    }
}

impl HistoryLayoutCache {
    /// Full replay may need the configured suffix even when active rows
    /// currently cover it. Keep another viewport for shrinkage and rubber.
    fn budget(replay: usize, height: usize) -> usize {
        replay.max(height).saturating_add(height)
    }

    /// Returns true when the cached coordinate system had to change. Edits
    /// touching discarded rows cannot be compared to terminal scrollback:
    /// reconstruct the replay suffix and invalidate instead.
    fn prepare(&mut self, st: &mut SharedState, full: bool) -> bool {
        let dirty = st.layout.history_dirty_from.unwrap_or(0);
        let changed = self.generation != st.layout.history_generation;
        if (changed && (dirty < self.first_entry || full)) || self.width != st.terminal.width {
            *self = Self::rebuild(st);
            st.layout.history_dirty_from = None;
            return true;
        }

        self.refresh(st);
        let needed = st
            .terminal
            .redraw_history_size
            .max(st.terminal.height.max(1));
        if self.first_entry != 0 && self.lines.len() < needed {
            // A larger replay setting or a large deletion needs older rows.
            *self = Self::rebuild(st);
            return true;
        }
        false
    }

    /// Refresh only the changed suffix in the current coordinate system.
    fn refresh(&mut self, st: &mut SharedState) -> usize {
        if self.width == st.terminal.width && self.generation == st.layout.history_generation {
            return 0;
        }

        let previous_generation = self.generation;
        let previous_entry_count = self.first_entry + self.entry_line_offsets.len() - 1;
        let dirty_from = st.layout.history_dirty_from.take().unwrap_or(0);
        let line_start = self.entry_line_offsets[dirty_from - self.first_entry];
        let append_only = self.width == st.terminal.width && dirty_from == previous_entry_count;

        self.lines.truncate(line_start);
        self.sources.truncate(line_start);
        self.entry_line_offsets
            .truncate(dirty_from - self.first_entry + 1);
        for id in &st.layout.history[dirty_from..] {
            layout_id_list(
                std::slice::from_ref(id),
                &st.layout.blocks,
                &st.layout.block_debug_ids,
                st.terminal.width,
                &mut self.lines,
                &mut self.sources,
            );
            self.entry_line_offsets.push(self.lines.len());
        }

        self.width = st.terminal.width;
        self.previous_generation = previous_generation;
        self.generation = st.layout.history_generation;
        self.appended_from_line = append_only.then_some(line_start);
        st.layout.history.len().saturating_sub(dirty_from)
    }

    /// Rebuilds an independent cache without consuming redraw dirty state.
    fn rebuild(st: &SharedState) -> Self {
        let mut cache = Self {
            width: st.terminal.width,
            generation: st.layout.history_generation,
            ..Self::default()
        };
        // Visit the newest blocks first. Reverse each block locally, then
        // reverse once globally so wrapped-row source indices stay intact.
        let budget = Self::budget(st.terminal.redraw_history_size, st.terminal.height.max(1));
        cache.first_entry = st.layout.history.len();
        for id in st.layout.history.iter().rev() {
            let start = cache.lines.len();
            layout_id_list(
                std::slice::from_ref(id),
                &st.layout.blocks,
                &st.layout.block_debug_ids,
                st.terminal.width,
                &mut cache.lines,
                &mut cache.sources,
            );
            cache.lines[start..].reverse();
            cache.sources[start..].reverse();
            cache.first_entry -= 1;
            cache.entry_line_offsets.push(cache.lines.len());
            if cache.lines.len() >= budget {
                break;
            }
        }
        cache.lines.reverse();
        cache.sources.reverse();
        cache.entry_line_offsets.reverse();
        for offset in &mut cache.entry_line_offsets {
            *offset = cache.lines.len() - *offset;
        }
        cache.trim(cache.lines.len().saturating_sub(budget));
        cache
    }

    fn trim(&mut self, rows: usize) {
        if rows == 0 {
            return;
        }
        let entries = self
            .entry_line_offsets
            .partition_point(|&offset| offset < rows);
        self.first_entry += entries;
        discard_prefix(&mut self.entry_line_offsets, entries);
        for offset in &mut self.entry_line_offsets {
            *offset -= rows;
        }
        discard_prefix(&mut self.lines, rows);
        discard_prefix(&mut self.sources, rows);
    }

    /// Wait until scrolling has emitted every newly appended row, including
    /// an arbitrarily large batch. Rebase both caches together in viewport
    /// sized batches, leaving the physical Screen untouched.
    fn roll(&mut self, model: &mut TerminalModel, replay: usize, height: usize) {
        let rows = self
            .lines
            .len()
            .saturating_sub(Self::budget(replay, height));
        if rows < height {
            return;
        }
        // ast-grep-ignore: debug-assert-expression-must-not-mutate
        debug_assert!(rows < model.viewport_start);
        self.trim(rows);
        model.viewport_start -= rows;
        model.history_height -= rows;
        discard_prefix(&mut model.known_lines, rows);
        discard_prefix(&mut model.known_sources, rows);
    }
}

/// Release oversized backing arrays after e.g. a single huge response.
fn discard_prefix<T>(values: &mut Vec<T>, count: usize) {
    values.drain(..count);
    if values.capacity() / 2 > values.len() {
        values.shrink_to_fit();
    }
}

/// Layout for everything after persistent history.
struct TailLayout {
    /// Lines for above-active plus fixed prompt/status/suggestions rows.
    lines: Vec<CellRow>,
    /// Source block/zone for each tail line.
    sources: Vec<LineSource>,
    /// Number of leading `lines` entries that belong to above-active.
    active_height: usize,
    /// Absolute cursor row after persistent history is prepended.
    cursor_row: usize,
    /// Cursor column.
    cursor_col: usize,
}

impl TailLayout {
    fn fixed_height(&self) -> usize {
        self.lines.len().saturating_sub(self.active_height)
    }
}

/// Result of laying out all content.
struct LayoutAll {
    /// All rendered lines without rubber (log + fixed area).
    all_lines: Vec<CellRow>,
    /// Source block/zone for each rendered line.
    line_sources: Vec<LineSource>,
    /// Index in `all_lines` where the fixed area starts.
    ///
    /// Lines before this are scrollable log content. Lines from this point on
    /// are the prompt/status/suggestions area. Rubber rows may be inserted at
    /// this boundary to absorb visible log shrinkage without moving the fixed
    /// area upward.
    log_end: usize,
    /// Persistent-history generation used to build this layout.
    history_generation: TerminalHistoryGeneration,
    /// Terminal width used to build persistent-history lines.
    history_width: usize,
    /// Number of leading log rows owned by persistent history.
    history_height: usize,
    /// Absolute cursor row in `all_lines`.
    cursor_row: usize,
    /// Cursor column.
    cursor_col: usize,
}

struct ViewPlan {
    /// Full repaint semantics follow cursor positioning inside DEC 2026.
    accessibility: Vec<u8>,
    /// Top row of the physical terminal viewport within `render_lines`.
    viewport_start: usize,
    rubber_height: usize,
    render_lines: Vec<CellRow>,
    cursor_row: usize,
}

impl ViewPlan {
    fn visible_start(&self, _height: usize) -> usize {
        self.viewport_start.min(self.render_lines.len())
    }

    fn visible_lines(&self, height: usize) -> &[CellRow] {
        let start = self.visible_start(height);
        let end = (start + height).min(self.render_lines.len());
        &self.render_lines[start..end]
    }

    fn cursor_in_visible(&self, height: usize) -> usize {
        self.cursor_row.saturating_sub(self.visible_start(height))
    }
}

struct PlanMetrics {
    viewport_start: usize,
    rubber_height: usize,
    render_len: usize,
    cursor_row: usize,
}

/// Renderer-side model of the terminal content Tau believes it owns.
///
/// `viewport_start` is the top row of the physical terminal viewport within
/// the most recent planned `render_lines`. Rows before
/// `viewport_start.min(known_lines.len())` are scrollable log rows already in
/// terminal scrollback. `rubber_height` is temporary blank space inserted
/// between log and fixed rows to absorb visible shrinkage before pulling rows
/// back from scrollback.
#[derive(Default)]
struct TerminalModel {
    /// Deduplicates updates at the final physical cursor anchor.
    accessibility: osc508::Publisher,
    /// Cursor shape last emitted by the redraw writer.
    cursor_shape: Option<CursorShape>,
    /// First absolute row currently represented by the physical viewport.
    viewport_start: usize,
    /// Temporary blank rows retaining the viewport after visible shrinkage.
    rubber_height: usize,
    /// Persistent-history generation represented by `known_lines`.
    history_generation: TerminalHistoryGeneration,
    /// Width used for the represented persistent-history layout.
    history_width: usize,
    /// Leading persistent-history rows in `known_lines`.
    history_height: usize,
    /// Mutable active rows following persistent history in `known_lines`.
    active_height: usize,
    /// Complete represented log rows, including hidden scrollback.
    known_lines: Vec<CellRow>,
    /// Source metadata parallel to `known_lines`.
    known_sources: Vec<LineSource>,
}

impl TerminalModel {
    fn desired_viewport_start(layout: &LayoutAll, height: usize) -> usize {
        layout.all_lines.len().saturating_sub(height)
    }

    fn history_cache_matches(&self, history: &HistoryLayoutCache) -> bool {
        self.history_generation == history.generation
            && self.history_width == history.width
            && history.lines.len() <= self.known_lines.len()
            && history.sources.len() <= self.known_sources.len()
    }

    fn history_append_matches(&self, history: &HistoryLayoutCache) -> bool {
        self.history_generation == history.previous_generation
            && self.history_width == history.width
            && history.appended_from_line == Some(self.history_height)
            // History is inserted before the mutable active zone. If active rows
            // existed in the prior frame, an append can replace rather than
            // merely follow those rows; use the full hidden-prefix check.
            && self.active_height == 0
    }

    fn hidden_prefix_changed(&self, layout: &LayoutAll) -> bool {
        hidden_lines_changed(
            &self.known_lines,
            &layout.all_lines[..layout.log_end],
            self.viewport_start.min(layout.log_end),
        )
    }

    fn changed_hidden_line(&self, layout: &LayoutAll) -> Option<usize> {
        changed_line_in_range(
            &self.known_lines,
            &layout.all_lines[..layout.log_end],
            0..self.viewport_start.min(layout.log_end),
        )
    }

    fn build_plan(layout: &LayoutAll, viewport_start: usize, rubber_height: usize) -> ViewPlan {
        let mut render_lines = Vec::with_capacity(layout.all_lines.len() + rubber_height);
        render_lines.extend_from_slice(&layout.all_lines[..layout.log_end]);
        render_lines
            .extend(std::iter::repeat_with(|| CellRow::new(Vec::new())).take(rubber_height));
        render_lines.extend_from_slice(&layout.all_lines[layout.log_end..]);

        let cursor_row = if layout.log_end <= layout.cursor_row {
            layout.cursor_row + rubber_height
        } else {
            layout.cursor_row
        };

        ViewPlan {
            accessibility: Vec::new(),
            viewport_start,
            rubber_height,
            render_lines,
            cursor_row,
        }
    }

    fn full_redraw_plan(layout: &LayoutAll, height: usize) -> ViewPlan {
        let plan = Self::build_plan(layout, Self::desired_viewport_start(layout, height), 0);
        Self::keep_cursor_visible(plan, height)
    }

    #[cfg(test)]
    fn bottom_aligned_plan(layout: &LayoutAll, height: usize) -> ViewPlan {
        let mut plan = Self::build_plan(layout, Self::desired_viewport_start(layout, height), 0);
        plan.viewport_start = plan.visible_start(height);
        plan
    }

    fn keep_cursor_visible(mut plan: ViewPlan, height: usize) -> ViewPlan {
        let height = height.max(1);
        let bottom_start = plan.visible_start(height);
        let viewport_start = viewport_start_with_cursor(
            bottom_start,
            plan.cursor_row,
            plan.render_lines.len(),
            height,
        );

        if viewport_start < bottom_start {
            let viewport_end = (viewport_start + height).min(plan.render_lines.len());
            plan.render_lines.truncate(viewport_end);
        }

        plan.viewport_start = plan.visible_start(height);
        plan
    }

    fn plan_metrics(
        &self,
        log_height: usize,
        fixed_height: usize,
        cursor_row: usize,
        height: usize,
    ) -> PlanMetrics {
        let height = height.max(1);
        let viewport_start = self.viewport_start.min(log_height);
        let mut rubber_height = self.rubber_height;

        if fixed_height < height {
            let occupied = log_height.saturating_sub(viewport_start) + rubber_height + fixed_height;
            if occupied < height {
                // Only create rubber after the viewport has overflowed once.
                // Before that, keep the normal terminal behavior where the
                // prompt follows the transcript instead of being bottom-pinned.
                if 0 < self.viewport_start || 0 < rubber_height {
                    rubber_height += height - occupied;
                }
            } else if height < occupied {
                let overflow = occupied - height;
                let consume_rubber = rubber_height.min(overflow);
                rubber_height -= consume_rubber;
            }
        } else {
            rubber_height = 0;
        }

        let render_len = log_height + rubber_height + fixed_height;
        let cursor_row = if log_height <= cursor_row {
            cursor_row + rubber_height
        } else {
            cursor_row
        };
        let bottom_start = render_len.saturating_sub(height);
        let visible_start =
            viewport_start_with_cursor(bottom_start, cursor_row, render_len, height);
        let render_len = if visible_start < bottom_start {
            (visible_start + height).min(render_len)
        } else {
            render_len
        };

        PlanMetrics {
            viewport_start: render_len.saturating_sub(height),
            rubber_height,
            render_len,
            cursor_row,
        }
    }

    fn plan_view(&self, layout: &LayoutAll, height: usize) -> ViewPlan {
        let fixed_height = layout.all_lines.len().saturating_sub(layout.log_end);
        let metrics = self.plan_metrics(layout.log_end, fixed_height, layout.cursor_row, height);
        let mut plan = Self::build_plan(layout, metrics.viewport_start, metrics.rubber_height);
        plan.cursor_row = metrics.cursor_row;
        plan.render_lines.truncate(metrics.render_len);
        plan.viewport_start = metrics.viewport_start;
        plan
    }

    fn apply_fast_plan(
        &mut self,
        history: &HistoryLayoutCache,
        tail: &TailLayout,
        metrics: &PlanMetrics,
    ) {
        self.viewport_start = metrics.viewport_start;
        self.rubber_height = metrics.rubber_height;
        self.history_generation = history.generation;
        self.history_width = history.width;
        self.known_lines.truncate(self.history_height);
        self.known_sources.truncate(self.history_height);
        self.known_lines
            .extend_from_slice(&history.lines[self.history_height..]);
        self.known_sources
            .extend_from_slice(&history.sources[self.history_height..]);
        self.history_height = history.lines.len();
        self.active_height = tail.active_height;
        self.known_lines
            .extend_from_slice(&tail.lines[..tail.active_height]);
        self.known_sources
            .extend_from_slice(&tail.sources[..tail.active_height]);
    }

    fn reset_to_layout(&mut self, layout: &LayoutAll, viewport_start: usize, rubber_height: usize) {
        self.viewport_start = viewport_start;
        self.rubber_height = rubber_height;
        self.history_generation = layout.history_generation;
        self.history_width = layout.history_width;
        self.history_height = layout.history_height;
        self.active_height = layout.log_end.saturating_sub(layout.history_height);
        self.known_lines = layout.all_lines[..layout.log_end].to_vec();
        self.known_sources = layout.line_sources[..layout.log_end].to_vec();
    }
}

fn prompt_input_max_rows(terminal_height: usize) -> usize {
    (terminal_height.max(1) * PROMPT_INPUT_MAX_HEIGHT_PERCENT / 100).max(1)
}

fn prompt_scroll_indicator_rows(
    show_indicator: bool,
    buffer_non_empty: bool,
    total_rows: usize,
    cap_rows: usize,
) -> usize {
    usize::from(show_indicator && buffer_non_empty && 2 <= cap_rows && cap_rows < total_rows)
}

fn prompt_editable_rows(total_rows: usize, cap_rows: usize, indicator_rows: usize) -> usize {
    cap_rows
        .saturating_sub(indicator_rows)
        .max(1)
        .min(total_rows.max(1))
}

fn prompt_scroll_indicator_text(
    start: usize,
    visible_rows: usize,
    total_rows: usize,
    width: usize,
) -> String {
    let end = (start + visible_rows).min(total_rows);
    let hidden_above = start;
    let hidden_below = total_rows.saturating_sub(end);
    let full = format!(
        "↕ prompt rows {}-{}/{}  ↑{} ↓{}",
        start + 1,
        end,
        total_rows,
        hidden_above,
        hidden_below
    );
    if display_width(&full) <= width {
        return full;
    }
    let compact = format!("↕ ↑{} ↓{}", hidden_above, hidden_below);
    if display_width(&compact) <= width {
        return compact;
    }
    truncate_to_width("↕", width)
}

fn layout_tail(st: &SharedState, history_height: usize) -> TailLayout {
    let width = st.terminal.width;
    let mut lines: Vec<CellRow> = Vec::new();
    let mut sources: Vec<LineSource> = Vec::new();

    layout_active(&st.layout, width, &mut lines, &mut sources);
    let active_height = lines.len();
    layout_id_list(
        &st.layout.above_sticky,
        &st.layout.blocks,
        &st.layout.block_debug_ids,
        width,
        &mut lines,
        &mut sources,
    );

    let above_end = history_height + lines.len();

    let mut input_content = st.editor.styled_prompt();
    if st.editor.buffer.is_empty() {
        for span in st.editor.input_placeholder.spans() {
            input_content.push(span.clone());
        }
    } else {
        st.editor.append_buffer(&mut input_content);
    }
    // Preserve a trailing-newline blank row so a buffer ending in
    // `\n` (the user just hit Shift+Enter / Alt+Enter) gives the
    // cursor somewhere to sit and the prompt grows immediately
    // rather than only after the next typed character.
    let mut input_lines = layout_lines()
        .content(&input_content)
        .width(width)
        .preserve_last_newline(true)
        .call();

    let left_cols = st.editor.prompt_width(width);
    let (buffer_cursor_row, cursor_col) =
        buffer_position_for_byte(&st.editor.buffer, st.editor.cursor, width, left_cols);
    // Prompt input is special because it owns a visible cursor. When the
    // cursor sits at the end and the final column has just been filled, it
    // must appear immediately at column 0 of the next visual row, growing the
    // prompt height before any further character is typed. This is easy to
    // overlook and has regressed repeatedly. Do not move this behavior into
    // general block layout: static blocks have no cursor and must not gain a
    // phantom trailing row just because their content exactly fills a line.
    while input_lines.len() <= buffer_cursor_row {
        input_lines.push(Vec::new());
    }

    if !st.editor.right_prompt.is_empty() && !input_lines.is_empty() {
        let first_line = &input_lines[0];
        let right_cells = st.editor.right_prompt.to_cells();
        let first_cols: usize = first_line.iter().map(|c| c.col_width()).sum();
        let right_cols: usize = right_cells.iter().map(|c| c.col_width()).sum();
        let needed = first_cols + 1 + right_cols;
        if needed <= width && input_lines.len() == 1 {
            let padding = width - first_cols - right_cols;
            let mut padded = first_line.clone();
            padded.extend(std::iter::repeat_n(Cell::plain(' '), padding));
            padded.extend(right_cells);
            input_lines[0] = padded;
        }
    }

    let input_total_rows = input_lines.len().max(1);
    let cap_rows = prompt_input_max_rows(st.terminal.height);
    let indicator_rows = prompt_scroll_indicator_rows(
        st.editor.show_prompt_scroll_indicator || st.editor.modal.enabled(),
        !st.editor.buffer.is_empty(),
        input_total_rows,
        cap_rows,
    );
    let visible_input_rows = prompt_editable_rows(input_total_rows, cap_rows, indicator_rows);
    let viewport_start = viewport_start_with_cursor(
        st.editor.input_viewport_start,
        buffer_cursor_row,
        input_total_rows,
        visible_input_rows,
    );
    let cursor_row = above_end + indicator_rows + buffer_cursor_row.saturating_sub(viewport_start);

    if indicator_rows == 1 {
        let show_scroll = st.editor.show_prompt_scroll_indicator;
        let mut row = Vec::new();
        if st.editor.modal.enabled() && (viewport_start != 0 || !show_scroll) {
            // Repeat only the first visual row of a custom marker, leaving
            // space for the scroll arrow when both can fit.
            let marker_width = width.saturating_sub(usize::from(show_scroll)).max(1);
            row = layout_lines()
                .content(&st.editor.styled_prompt())
                .width(marker_width)
                .call()
                .into_iter()
                .next()
                .unwrap_or_default();
        }
        let remaining = width.saturating_sub(row.iter().map(Cell::col_width).sum());
        if show_scroll && remaining != 0 {
            row.extend(
                StyledText::from(prompt_scroll_indicator_text(
                    viewport_start,
                    visible_input_rows,
                    input_total_rows,
                    remaining,
                ))
                .to_cells(),
            );
        }
        sources.push(LineSource::InputScrollIndicator);
        fill_input_background(&mut row, width, st.editor.input_background);
        lines.push(row.into());
    }

    let viewport_end = (viewport_start + visible_input_rows).min(input_lines.len());
    for (wrapped_row, mut line) in input_lines
        .into_iter()
        .enumerate()
        .skip(viewport_start)
        .take(viewport_end.saturating_sub(viewport_start))
    {
        sources.push(LineSource::Input { wrapped_row });
        fill_input_background(&mut line, width, st.editor.input_background);
        lines.push(line.into());
    }
    if st
        .editor
        .pending_paste
        .as_ref()
        .is_some_and(|paste| !paste.failed)
    {
        let notice = StyledText::from("Uploading blob; Ctrl-C to cancel");
        for line in layout_lines().content(&notice).width(width).call() {
            sources.push(LineSource::PasteUpload);
            lines.push(line.into());
        }
    }
    if let Some(status) = &st.terminal.clipboard_export_status {
        let text = StyledText::from(truncate_to_width(status, width));
        lines.push(text.to_cells().into());
        sources.push(LineSource::ClipboardExport);
    }
    layout_id_list(
        &st.layout.suggestions,
        &st.layout.blocks,
        &st.layout.block_debug_ids,
        width,
        &mut lines,
        &mut sources,
    );
    layout_id_list(
        &st.layout.below,
        &st.layout.blocks,
        &st.layout.block_debug_ids,
        width,
        &mut lines,
        &mut sources,
    );

    TailLayout {
        lines,
        sources,
        active_height,
        cursor_row,
        cursor_col,
    }
}

/// Paints only input rows, preserving foreground and emphasis while filling
/// gaps.
fn fill_input_background(row: &mut Vec<Cell>, width: usize, background: Option<Color>) {
    let Some(background) = background else {
        return;
    };
    for cell in row.iter_mut() {
        cell.style.bg.get_or_insert(background);
    }
    let columns: usize = row.iter().map(Cell::col_width).sum();
    row.extend(std::iter::repeat_n(
        Cell::new(' ', Style::default().bg(background)),
        width.saturating_sub(columns),
    ));
}

fn layout_all_from_cached_history(history: &HistoryLayoutCache, tail: TailLayout) -> LayoutAll {
    let log_end = history.lines.len() + tail.active_height;
    let cursor_row = tail.cursor_row;
    let cursor_col = tail.cursor_col;
    let mut all_lines = Vec::with_capacity(history.lines.len() + tail.lines.len());
    all_lines.extend_from_slice(&history.lines);
    all_lines.extend(tail.lines);

    let mut line_sources = Vec::with_capacity(history.sources.len() + tail.sources.len());
    line_sources.extend_from_slice(&history.sources);
    line_sources.extend(tail.sources);

    LayoutAll {
        all_lines,
        line_sources,
        log_end,
        history_generation: history.generation,
        history_width: history.width,
        history_height: history.lines.len(),
        cursor_row,
        cursor_col,
    }
}

/// Lays out the full content (history + above + input + below).
#[cfg(test)]
fn layout_all(st: &SharedState) -> LayoutAll {
    let history = HistoryLayoutCache::rebuild(st);
    let tail = layout_tail(st, history.lines.len());
    layout_all_from_cached_history(&history, tail)
}

fn visible_lines_from_parts(
    history_lines: &[CellRow],
    tail: &TailLayout,
    metrics: &PlanMetrics,
) -> Vec<CellRow> {
    render_rows_from(history_lines, tail, metrics, metrics.viewport_start)
}

/// Materializes rendered rows from `start` through the current plan end.
fn render_rows_from(
    history_lines: &[CellRow],
    tail: &TailLayout,
    metrics: &PlanMetrics,
    start: usize,
) -> Vec<CellRow> {
    let history_height = history_lines.len();
    let log_height = history_height + tail.active_height;
    let fixed_start = log_height + metrics.rubber_height;
    let mut rows = Vec::with_capacity(metrics.render_len.saturating_sub(start));

    for idx in start..metrics.render_len {
        if idx < history_height {
            rows.push(
                history_lines
                    .get(idx)
                    .expect("requested history row should exist")
                    .clone(),
            );
        } else if idx < log_height {
            rows.push(
                tail.lines
                    .get(idx - history_height)
                    .expect("requested active row should exist")
                    .clone(),
            );
        } else if idx < fixed_start {
            rows.push(CellRow::new(Vec::new()));
        } else {
            rows.push(
                tail.lines
                    .get(tail.active_height + idx - fixed_start)
                    .expect("requested fixed row should exist")
                    .clone(),
            );
        }
    }

    rows
}

/// Builds the bounded scrolling input rebased at the prior viewport.
fn scrolling_suffix(
    history_lines: &[CellRow],
    tail: &TailLayout,
    metrics: &PlanMetrics,
    terminal_model: &TerminalModel,
) -> Vec<CellRow> {
    render_rows_from(history_lines, tail, metrics, terminal_model.viewport_start)
}

// --- Redraw thread ---

enum RenderFrame {
    Fast {
        tail: TailLayout,
        metrics: PlanMetrics,
    },
    Full {
        layout: LayoutAll,
    },
}

struct RedrawPass {
    /// OSC 508 controls and optional matched menu projection.
    accessibility_control: &'static [u8],
    accessibility: Option<Arc<osc508::Frame>>,
    width: usize,
    height: usize,
    size_changed: bool,
    force_full: bool,
    /// Active cursor shape captured with the frame.
    cursor_shape: CursorShape,
    sync_gen: RedrawSyncGeneration,
    /// Process-local editor revision captured with layout for opt-in paste
    /// diagnostics; a flushed frame does not prove terminal receipt or paint.
    editor_revision: u64,
    pending_raw: Vec<String>,
    /// A changed pane report, emitted outside the screen frame.
    program_status: Option<ProgramStatus>,
    /// Clipboard controls emitted outside the frame and never logged.
    clipboard_control: Vec<u8>,
    redraw_history_size: usize,
    frame: RenderFrame,
    /// Bounded opaque observations captured with this frame's layout.
    presentation_observations: Option<CapturedPresentationObservations>,
}

struct FullRenderMark {
    reason: &'static str,
    prev_visible_start: usize,
    visible_start: usize,
    height: usize,
    changed_line: Option<usize>,
    previous_source: Option<LineSource>,
}

struct FullRenderMarkInput {
    reason: &'static str,
    changed_line: Option<usize>,
    previous_source: Option<LineSource>,
}

fn redraw_loop(
    state: Arc<Mutex<SharedState>>,
    notify_rx: tau_blocking_notify_channel::Receiver,
    writer: Box<dyn Write + Send>,
    input_tx: path_std_sync::mpsc::Sender<InputMessage>,
    sync_condvar: &std::sync::Condvar,
) {
    let mut writer = BufWriter::new(writer);
    let (w, h) = {
        let st = state.lock().expect("term state mutex poisoned");
        (st.terminal.width, st.terminal.height)
    };
    let mut screen = Screen::new(w);
    let mut prev_width = w;
    let mut prev_height = h;
    let mut history_cache = HistoryLayoutCache {
        width: w,
        ..Default::default()
    };
    let mut terminal_model = TerminalModel::default();

    loop {
        if render_shutdown_if_requested(
            &state,
            &mut writer,
            &mut screen,
            &terminal_model,
            &mut history_cache,
            prev_width,
            sync_condvar,
        ) {
            break;
        }

        if !wait_for_redraw_or_sync(&state, &notify_rx) {
            break;
        }

        tracing::trace!(
            target: "tau_cli_term_raw::frontend_progress",
            "redraw prepare started"
        );
        let pass = match prepare_redraw_pass(
            &state,
            &mut history_cache,
            &terminal_model,
            prev_width,
            prev_height,
            sync_condvar,
        ) {
            Some(pass) => pass,
            None => continue,
        };
        let write_started = path_std_time::Instant::now();
        tracing::trace!(
            target: "tau_cli_term_raw::frontend_progress",
            "terminal write started"
        );
        let render_result = render_redraw_pass(
            &state,
            &mut writer,
            &mut screen,
            &history_cache,
            &mut terminal_model,
            &pass,
        );
        let write_elapsed = write_started.elapsed();
        if let Err(error) = render_result {
            trace_failed_presentation_observations(&state, &pass, "write", write_elapsed, &error);
            fail_terminal_output(&state, &input_tx, sync_condvar, error);
            discard_failed_output(writer);
            return;
        }
        tracing::trace!(
            target: "tau_cli_term_raw::frontend_progress",
            write_us = write_elapsed.as_micros(),
            "terminal write finished; flush started"
        );
        let flush_started = path_std_time::Instant::now();
        let output_result = writer.flush();
        let flush_elapsed = flush_started.elapsed();
        if let Err(error) = output_result {
            trace_failed_presentation_observations(&state, &pass, "flush", flush_elapsed, &error);
            fail_terminal_output(&state, &input_tx, sync_condvar, error);
            discard_failed_output(writer);
            return;
        }
        tracing::trace!(
            target: "tau_cli_term_raw::frontend_progress",
            write_us = write_elapsed.as_micros(),
            flush_us = flush_elapsed.as_micros(),
            editor_revision = pass.editor_revision,
            "terminal write and flush finished"
        );
        trace_flushed_presentation_observations(&state, &pass);
        if (Duration::from_millis(500) <= write_elapsed
            || Duration::from_millis(500) <= flush_elapsed)
            && admit_stall_warning()
        {
            tracing::warn!(
                target: "tau_cli_term_raw::frontend_progress",
                write_ms = write_elapsed.as_millis(),
                flush_ms = flush_elapsed.as_millis(),
                "terminal output stalled"
            );
        }

        history_cache.roll(&mut terminal_model, pass.redraw_history_size, pass.height);
        prev_width = pass.width;
        prev_height = pass.height;

        if let Err(error) = write_clipboard_export_packet(&state, &mut writer) {
            fail_terminal_output(&state, &input_tx, sync_condvar, error);
            discard_failed_output(writer);
            return;
        }
        complete_redraw_sync(&state, pass.sync_gen, sync_condvar);
    }
}

/// Admits at most one bounded packet after any already-captured ordinary
/// controls.
///
/// No state lock spans I/O. Cancellation linearizes before admission or retires
/// the remainder while this single in-flight packet finishes. Handoff sync
/// cannot complete until this packet has flushed.
fn write_clipboard_export_packet(
    state: &Arc<Mutex<SharedState>>,
    writer: &mut impl Write,
) -> io::Result<()> {
    let packet = {
        let mut st = state.lock().expect("term state mutex poisoned");
        if st.terminal.external_paused
            || st.terminal.input_shutdown
            || st.terminal.shutdown
            || st.terminal.output_failure.is_some()
        {
            st.terminal.stop_clipboard_export();
            return Ok(());
        }
        let Some(export) = st.terminal.clipboard_export.as_mut() else {
            return Ok(());
        };
        if path_std_time::Instant::now() >= export.deadline {
            // The input owner's combined deadline retires this reservation and
            // queues the reset/probe without blocking on terminal output.
            return Ok(());
        }
        let packet = export.admit_packet();
        st.terminal.clipboard_export_inflight = packet.is_some();
        packet
    };
    if let Some(packet) = packet {
        let result = writer.write_all(&packet).and_then(|()| writer.flush());
        let mut st = state.lock().expect("term state mutex poisoned");
        st.terminal.clipboard_export_inflight = false;
        if result.is_err() {
            st.terminal
                .finish_clipboard_export("Clipboard outcome unknown (terminal output failed).");
        }
        result?;
    }
    Ok(())
}

/// Drops a failed buffered writer without retrying bytes retained in its
/// userspace buffer.
fn discard_failed_output(writer: BufWriter<Box<dyn Write + Send>>) {
    let _ = writer.into_parts();
}

fn render_shutdown_if_requested(
    state: &Arc<Mutex<SharedState>>,
    writer: &mut BufWriter<Box<dyn Write + Send>>,
    screen: &mut Screen,
    terminal_model: &TerminalModel,
    history: &mut HistoryLayoutCache,
    prev_width: usize,
    sync_condvar: &std::sync::Condvar,
) -> bool {
    let mut st = state.lock().expect("term state mutex poisoned");
    if !st.terminal.shutdown {
        return false;
    }
    if st.terminal.external_paused && !st.terminal.exit_prepared {
        st.terminal.sync_completed = st.terminal.sync_requested;
        drop(st);
        sync_condvar.notify_all();
        return true;
    }

    // Final render + move cursor below all content.
    let reset = st.terminal.invalidate_screen;
    let rebased = history.prepare(&mut st, reset);
    let layout = layout_all_from_cached_history(history, layout_tail(&st, history.lines.len()));
    let height = st.terminal.height.max(1);
    let plan = if reset || rebased {
        TerminalModel::full_redraw_plan(&layout, height)
    } else {
        terminal_model.plan_view(&layout, height)
    };
    let visible = plan.visible_lines(height);
    let cursor_in_visible = plan.cursor_in_visible(height);
    let status_reset = st.terminal.program_status.release();
    drop(st);

    if let Some(reset) = status_reset {
        let _ = writer.write_all(reset.sequence());
    }
    screen.set_width(prev_width);
    let _ = screen.update(writer, visible, (cursor_in_visible, layout.cursor_col));
    let below = plan.render_lines.len().saturating_sub(plan.cursor_row + 1);
    for _ in 0..=below {
        let _ = writer.queue(crossterm::style::Print("\r\n"));
    }
    let _ = writer.flush();
    {
        let mut st = state.lock().expect("term state mutex poisoned");
        st.terminal.sync_completed = st.terminal.sync_requested;
    }
    sync_condvar.notify_all();
    true
}

fn wait_for_redraw_or_sync(
    state: &Arc<Mutex<SharedState>>,
    notify_rx: &tau_blocking_notify_channel::Receiver,
) -> bool {
    // If a sync was requested but not yet completed, skip blocking on recv and
    // render immediately. Otherwise block until the next notification arrives.
    let trace_enabled = tracing::enabled!(
        target: "tau_cli_term_raw::frontend_progress",
        tracing::Level::TRACE
    );
    let lock_started = trace_enabled.then(path_std_time::Instant::now);
    let st = state.lock().expect("term state mutex poisoned");
    if let Some(lock_started) = lock_started {
        tracing::trace!(
            target: "tau_cli_term_raw::frontend_progress",
            lock_wait_us = lock_started.elapsed().as_micros(),
            stage = "notification_check",
            "terminal shared state acquired"
        );
    }
    if st.terminal.sync_completed < st.terminal.sync_requested
        || (!st.terminal.external_paused
            && st.terminal.redraw_suppression == 0
            && st.terminal.clipboard_export.as_ref().is_some_and(|export| {
                export.ready() && path_std_time::Instant::now() < export.deadline
            }))
    {
        return true;
    }
    drop(st);
    let notification_started = trace_enabled.then(path_std_time::Instant::now);
    let result = notify_rx.recv().is_ok();
    if let Some(notification_started) = notification_started {
        tracing::trace!(
            target: "tau_cli_term_raw::frontend_progress",
            notification_wait_us = notification_started.elapsed().as_micros(),
            "redraw notification wait finished"
        );
    }
    result
}

fn prepare_redraw_pass(
    state: &Arc<Mutex<SharedState>>,
    history_cache: &mut HistoryLayoutCache,
    terminal_model: &TerminalModel,
    prev_width: usize,
    prev_height: usize,
    sync_condvar: &std::sync::Condvar,
) -> Option<RedrawPass> {
    let trace_enabled = tracing::enabled!(
        target: "tau_cli_term_raw::frontend_progress",
        tracing::Level::TRACE
    );
    let lock_started = trace_enabled.then(path_std_time::Instant::now);
    let mut st = state.lock().expect("term state mutex poisoned");
    if let Some(lock_started) = lock_started {
        tracing::trace!(
            target: "tau_cli_term_raw::frontend_progress",
            lock_wait_us = lock_started.elapsed().as_micros(),
            stage = "redraw_prepare",
            "terminal shared state acquired"
        );
    }
    if st.terminal.redraw_suppression != 0 {
        // The notification that woke this pass has been consumed. Preserve it
        // for the outermost suppression guard so a no-op transaction cannot
        // swallow another producer's already-pending redraw.
        st.terminal.redraw_dirty_while_suppressed = true;
        st.terminal.sync_completed = st.terminal.sync_requested;
        sync_condvar.notify_all();
        return None;
    }
    if st.terminal.external_paused {
        st.terminal.sync_completed = st.terminal.sync_requested;
        sync_condvar.notify_all();
        return None;
    }
    let width = st.terminal.width;
    let height = st.terminal.height.max(1);
    let size_changed = prev_width != width || prev_height != height;
    // Take-and-clear so the flag is one-shot.
    let force_full = std::mem::take(&mut st.terminal.invalidate_screen);
    // Capture the sync generation we're rendering against. We must not advance
    // sync_completed beyond this value, because a later bump to sync_requested
    // may have arrived with state changes we haven't read yet.
    let sync_gen = st.terminal.sync_requested;
    let pending_raw = std::mem::take(&mut st.terminal.pending_raw);
    let clipboard_control = std::mem::take(&mut st.terminal.clipboard_control);
    let redraw_history_size = st.terminal.redraw_history_size;
    let presentation_observations =
        (!st.presentation_observations.is_empty()).then(|| st.presentation_observations.capture());

    let preparation_started = trace_enabled.then(path_std_time::Instant::now);
    let rebased = history_cache.prepare(&mut st, size_changed || force_full);
    let force_full = force_full || (rebased && !size_changed);
    let tail = layout_tail(&st, history_cache.lines.len());
    let mut accessibility_control: &[u8] = &[];
    let accessibility = st.terminal.accessibility.as_mut().and_then(|session| {
        accessibility_control = session.control();
        session
            .capture(&tail, history_cache.lines.len(), width)
            .map(Arc::new)
    });
    let log_height = history_cache.lines.len() + tail.active_height;
    let fixed_height = tail.fixed_height();
    let metrics = terminal_model.plan_metrics(log_height, fixed_height, tail.cursor_row, height);
    let can_fast = !size_changed
        && !force_full
        && ((terminal_model.history_cache_matches(history_cache)
            && metrics.viewport_start == terminal_model.viewport_start)
            || (terminal_model.history_append_matches(history_cache)
                && terminal_model.viewport_start <= metrics.viewport_start))
        && metrics.viewport_start <= history_cache.lines.len();
    let frame = if can_fast {
        RenderFrame::Fast { tail, metrics }
    } else {
        RenderFrame::Full {
            layout: layout_all_from_cached_history(history_cache, tail),
        }
    };
    let pass = RedrawPass {
        accessibility_control,
        accessibility,
        width,
        height,
        size_changed,
        force_full,
        cursor_shape: st.prompt_cursor_shape(),
        sync_gen,
        editor_revision: st.editor.revision,
        pending_raw,
        program_status: st.terminal.program_status.take_update(),
        clipboard_control,
        redraw_history_size,
        frame,
        presentation_observations,
    };
    if let Some(preparation_started) = preparation_started {
        tracing::trace!(
            target: "tau_cli_term_raw::frontend_progress",
            preparation_us = preparation_started.elapsed().as_micros(),
            "redraw layout prepared"
        );
    }
    Some(pass)
}

/// Reports only successful frame correlation after every pass write and flush.
fn trace_flushed_presentation_observations(_state: &Arc<Mutex<SharedState>>, pass: &RedrawPass) {
    let Some(observations) = &pass.presentation_observations else {
        return;
    };
    let flushed_at = path_std_time::Instant::now();
    for fact in &observations.facts {
        tracing::trace!(
            target: "tau_cli_term_raw::frontend_progress",
            delivery_id = fact.delivery_id.get(),
            fact = fact.fact,
            mutation_generation = fact.generation.get(),
            frame_generation = observations.generation.get(),
            mutation_to_flush_us = flushed_at.duration_since(fact.observed_at).as_micros(),
            "selected presentation mutation frame written and flushed"
        );
    }
    if observations.omitted != 0 {
        tracing::trace!(
            target: "tau_cli_term_raw::frontend_progress",
            frame_generation = observations.generation.get(),
            omitted = observations.omitted,
            "selected presentation flush observations omitted"
        );
    }
    #[cfg(test)]
    _state
        .lock()
        .expect("term state mutex poisoned")
        .presentation_observations
        .record_success_for_test(observations);
}

/// Reports bounded failed-pass context without making a successful-frame claim.
fn trace_failed_presentation_observations(
    _state: &Arc<Mutex<SharedState>>,
    pass: &RedrawPass,
    stage: &'static str,
    stage_elapsed: Duration,
    error: &io::Error,
) {
    let Some(observations) = &pass.presentation_observations else {
        return;
    };
    #[cfg(test)]
    _state
        .lock()
        .expect("term state mutex poisoned")
        .presentation_failure_test_records
        .push((
            stage,
            stage_elapsed.as_micros(),
            observations.facts.len(),
            observations.omitted,
        ));
    tracing::trace!(
        target: "tau_cli_term_raw::frontend_progress",
        stage,
        stage_us = stage_elapsed.as_micros(),
        frame_generation = observations.generation.get(),
        indeterminate_facts = observations.facts.len(),
        omitted = observations.omitted,
        error_kind = ?error.kind(),
        "selected presentation redraw pass failed or is indeterminate"
    );
}

fn render_redraw_pass(
    state: &Arc<Mutex<SharedState>>,
    writer: &mut BufWriter<Box<dyn Write + Send>>,
    screen: &mut Screen,
    history_cache: &HistoryLayoutCache,
    terminal_model: &mut TerminalModel,
    pass: &RedrawPass,
) -> io::Result<()> {
    // Pending escape sequences: emit before the frame so they sit outside any
    // synchronized-update bracket the renderer installs. SetUserVar and similar
    // OSC sequences don't affect visible state, so ordering relative to the
    // frame doesn't matter for correctness — putting them first just avoids any
    // chance of interleaving with a deferred frame.
    for seq in &pass.pending_raw {
        writer.write_all(seq.as_bytes())?;
    }
    if let Some(status) = pass.program_status {
        writer.write_all(status.sequence())?;
    }
    writer.write_all(&pass.clipboard_control)?;
    writer.write_all(pass.accessibility_control)?;
    if pass.force_full || terminal_model.cursor_shape != Some(pass.cursor_shape) {
        crossterm::queue!(writer, pass.cursor_shape.crossterm_style())?;
        terminal_model.cursor_shape = Some(pass.cursor_shape);
    }
    if pass.force_full {
        // The terminal was clobbered by an external program ($EDITOR returned).
        // Wipe Screen's cached idea of what's on the terminal so `full_render`
        // redraws from scratch.
        screen.invalidate();
    }

    match &pass.frame {
        RenderFrame::Fast { tail, metrics } => {
            render_fast_frame(
                writer,
                screen,
                history_cache,
                terminal_model,
                pass,
                tail,
                metrics,
            )?;
        }
        RenderFrame::Full { layout } => {
            render_full_frame(state, writer, screen, terminal_model, pass, layout)?;
        }
    }
    Ok(())
}

fn render_fast_frame(
    writer: &mut BufWriter<Box<dyn Write + Send>>,
    screen: &mut Screen,
    history_cache: &HistoryLayoutCache,
    terminal_model: &mut TerminalModel,
    pass: &RedrawPass,
    tail: &TailLayout,
    metrics: &PlanMetrics,
) -> io::Result<()> {
    screen.set_width(pass.width);
    if terminal_model.viewport_start < metrics.viewport_start {
        let previous_viewport_start = terminal_model.viewport_start;
        // `Screen` retains only the old visible rows. Rebase the bounded suffix
        // beginning at that viewport to row zero: `prev_viewport_top = 0` then
        // describes the same physical screen without copying or comparing older
        // terminal scrollback.
        let suffix = scrolling_suffix(&history_cache.lines, tail, metrics, terminal_model);
        let cursor_row = metrics.cursor_row.saturating_sub(previous_viewport_start);
        screen.render_scrolling(
            writer,
            &suffix,
            0,
            pass.height,
            (cursor_row, tail.cursor_col),
        )?;
    } else {
        let visible = visible_lines_from_parts(&history_cache.lines, tail, metrics);
        let cursor_in_visible = metrics.cursor_row.saturating_sub(metrics.viewport_start);
        screen.update(writer, &visible, (cursor_in_visible, tail.cursor_col))?;
    }
    writer.write_all(&terminal_model.accessibility.update(
        pass.accessibility.as_ref(),
        metrics.cursor_row.saturating_sub(metrics.viewport_start),
        pass.height,
        false,
    ))?;
    terminal_model.apply_fast_plan(history_cache, tail, metrics);
    Ok(())
}

fn render_full_frame(
    state: &Arc<Mutex<SharedState>>,
    writer: &mut BufWriter<Box<dyn Write + Send>>,
    screen: &mut Screen,
    terminal_model: &mut TerminalModel,
    pass: &RedrawPass,
    layout: &LayoutAll,
) -> io::Result<()> {
    if pass.size_changed || pass.force_full {
        let reason = if pass.size_changed {
            "size_changed"
        } else {
            "force_full"
        };
        render_marked_full_frame(
            state,
            writer,
            screen,
            terminal_model,
            pass,
            layout,
            FullRenderMarkInput {
                reason,
                changed_line: None,
                previous_source: None,
            },
        )?;
        return Ok(());
    }

    render_incremental_or_scroll_frame(state, writer, screen, terminal_model, pass, layout)
}

fn render_incremental_or_scroll_frame(
    state: &Arc<Mutex<SharedState>>,
    writer: &mut BufWriter<Box<dyn Write + Send>>,
    screen: &mut Screen,
    terminal_model: &mut TerminalModel,
    pass: &RedrawPass,
    layout: &LayoutAll,
) -> io::Result<()> {
    screen.set_width(pass.width);

    let hidden_prefix_changed = terminal_model.hidden_prefix_changed(layout);
    let incremental_plan = terminal_model.plan_view(layout, pass.height);
    let incremental_visible_start = incremental_plan.viewport_start;

    if incremental_visible_start < terminal_model.viewport_start {
        render_viewport_moved_up_frame(state, writer, screen, terminal_model, pass, layout)
    } else if hidden_prefix_changed {
        render_hidden_prefix_changed_frame(state, writer, screen, terminal_model, pass, layout)
    } else if terminal_model.viewport_start < incremental_visible_start {
        render_scrolling_frame(
            writer,
            screen,
            terminal_model,
            pass,
            layout,
            incremental_plan,
        )
    } else {
        render_diff_frame(
            writer,
            screen,
            terminal_model,
            pass,
            layout,
            incremental_plan,
        )
    }
}

fn render_marked_full_frame(
    state: &Arc<Mutex<SharedState>>,
    writer: &mut BufWriter<Box<dyn Write + Send>>,
    screen: &mut Screen,
    terminal_model: &mut TerminalModel,
    pass: &RedrawPass,
    layout: &LayoutAll,
    mark_input: FullRenderMarkInput,
) -> io::Result<()> {
    let mut plan = TerminalModel::full_redraw_plan(layout, pass.height);
    let viewport =
        full_render_effective_viewport_start(layout, &plan, pass.height, pass.redraw_history_size);
    plan.accessibility = terminal_model.accessibility.update(
        pass.accessibility.as_ref(),
        plan.cursor_row.saturating_sub(viewport),
        pass.height,
        true,
    );
    let mark = FullRenderMark {
        reason: mark_input.reason,
        prev_visible_start: terminal_model.viewport_start,
        visible_start: plan.viewport_start,
        height: pass.height,
        changed_line: mark_input.changed_line,
        previous_source: mark_input.previous_source,
    };
    mark_full_render(state, layout, mark);
    full_render(
        writer,
        screen,
        layout,
        &plan,
        pass.width,
        pass.height,
        pass.redraw_history_size,
    )?;
    reset_model_after_rendered_full_frame(terminal_model, pass, layout, plan);
    Ok(())
}

fn render_viewport_moved_up_frame(
    state: &Arc<Mutex<SharedState>>,
    writer: &mut BufWriter<Box<dyn Write + Send>>,
    screen: &mut Screen,
    terminal_model: &mut TerminalModel,
    pass: &RedrawPass,
    layout: &LayoutAll,
) -> io::Result<()> {
    // The desired viewport moved upward to keep the input cursor visible. Rows
    // that should re-enter the screen may currently exist only in terminal
    // scrollback, which cannot be pulled back incrementally. Since we are
    // repainting from scratch, discard any rubber and paint the new viewport
    // directly.
    render_marked_full_frame(
        state,
        writer,
        screen,
        terminal_model,
        pass,
        layout,
        FullRenderMarkInput {
            reason: "viewport_moved_up",
            changed_line: None,
            previous_source: None,
        },
    )
}

fn render_hidden_prefix_changed_frame(
    state: &Arc<Mutex<SharedState>>,
    writer: &mut BufWriter<Box<dyn Write + Send>>,
    screen: &mut Screen,
    terminal_model: &mut TerminalModel,
    pass: &RedrawPass,
    layout: &LayoutAll,
) -> io::Result<()> {
    // The terminal scrollback may contain rows whose logical content changed.
    // Clear it instead of trying to patch it incrementally. Since we are
    // repainting from scratch, discard any rubber and paint the new viewport
    // directly.
    let changed_line = terminal_model.changed_hidden_line(layout);
    let previous_source = changed_line
        .and_then(|idx| terminal_model.known_sources.get(idx))
        .cloned();
    render_marked_full_frame(
        state,
        writer,
        screen,
        terminal_model,
        pass,
        layout,
        FullRenderMarkInput {
            reason: "hidden_prefix_changed",
            changed_line,
            previous_source,
        },
    )
}

fn render_scrolling_frame(
    writer: &mut BufWriter<Box<dyn Write + Send>>,
    screen: &mut Screen,
    terminal_model: &mut TerminalModel,
    pass: &RedrawPass,
    layout: &LayoutAll,
    plan: ViewPlan,
) -> io::Result<()> {
    // Content pushed log rows off the top. Use the scrolling renderer
    // (Pi-style). Rubber is part of the virtual tail, so it shrinks before any
    // extra log row enters scrollback.
    screen.render_scrolling(
        writer,
        &plan.render_lines,
        terminal_model.viewport_start,
        pass.height,
        (plan.cursor_row, layout.cursor_col),
    )?;
    writer.write_all(&terminal_model.accessibility.update(
        pass.accessibility.as_ref(),
        plan.cursor_in_visible(pass.height),
        pass.height,
        false,
    ))?;
    terminal_model.reset_to_layout(layout, plan.viewport_start, plan.rubber_height);
    Ok(())
}

fn render_diff_frame(
    writer: &mut BufWriter<Box<dyn Write + Send>>,
    screen: &mut Screen,
    terminal_model: &mut TerminalModel,
    pass: &RedrawPass,
    layout: &LayoutAll,
    plan: ViewPlan,
) -> io::Result<()> {
    // No new scrollback rows — normal differential update. This includes
    // visible shrinkage: rubber grows instead of moving the viewport
    // upward.
    let visible = plan.visible_lines(pass.height);
    let cursor_in_visible = plan.cursor_in_visible(pass.height);
    screen.update(writer, visible, (cursor_in_visible, layout.cursor_col))?;
    writer.write_all(&terminal_model.accessibility.update(
        pass.accessibility.as_ref(),
        plan.cursor_in_visible(pass.height),
        pass.height,
        false,
    ))?;
    terminal_model.reset_to_layout(layout, plan.viewport_start, plan.rubber_height);
    Ok(())
}

fn reset_model_after_rendered_full_frame(
    terminal_model: &mut TerminalModel,
    pass: &RedrawPass,
    layout: &LayoutAll,
    plan: ViewPlan,
) {
    let viewport_start =
        full_render_effective_viewport_start(layout, &plan, pass.height, pass.redraw_history_size);
    terminal_model.reset_to_layout(layout, viewport_start, plan.rubber_height);
}

fn complete_redraw_sync(
    state: &Arc<Mutex<SharedState>>,
    sync_gen: RedrawSyncGeneration,
    sync_condvar: &std::sync::Condvar,
) {
    // Advance sync_completed to the generation we captured before rendering.
    // Using max() is defensive — renders are sequential so sync_gen is
    // monotonically increasing, but max() makes the invariant explicit.
    {
        let mut st = state.lock().expect("term state mutex poisoned");
        st.terminal.sync_completed = st.terminal.sync_completed.max(sync_gen);
    }
    sync_condvar.notify_all();
}

/// Records the first output error, releases terminal waiters, and wakes the
/// attachment's input owner.
fn fail_terminal_output(
    state: &Arc<Mutex<SharedState>>,
    input_tx: &path_std_sync::mpsc::Sender<InputMessage>,
    sync_condvar: &std::sync::Condvar,
    error: io::Error,
) {
    let mut st = state.lock().expect("term state mutex poisoned");
    if st.terminal.output_failure.is_none() {
        tracing::error!(
            target: "tau_cli_term_raw::redraw",
            error = %error,
            "terminal output failed; stopping attachment renderer"
        );
        st.terminal.output_failure = Some(OutputFailure::new(error));
    }
    st.terminal.input_shutdown = true;
    st.terminal
        .finish_clipboard_export("Clipboard outcome unknown (terminal output failed).");
    st.terminal.sync_completed = st.terminal.sync_requested;
    drop(st);
    sync_condvar.notify_all();
    let _ = input_tx.send(InputMessage::Shutdown);
}

fn changed_line_in_range(
    prev_all_lines: &[CellRow],
    all_lines: &[CellRow],
    range: std::ops::Range<usize>,
) -> Option<usize> {
    range
        .into_iter()
        .find(|idx| prev_all_lines.get(*idx) != all_lines.get(*idx))
}

fn mark_full_render(state: &Arc<Mutex<SharedState>>, layout: &LayoutAll, mark: FullRenderMark) {
    let full_render_count = {
        let mut st = state.lock().expect("term state mutex poisoned");
        st.terminal.full_render_count += 1;
        st.terminal.full_render_count
    };
    let current_source = mark
        .changed_line
        .and_then(|idx| layout.line_sources.get(idx))
        .cloned();
    let previous = describe_line_source(mark.previous_source.as_ref());
    let current = describe_line_source(current_source.as_ref());
    tracing::info!(
        target: "tau_cli_term_raw::redraw",
        full_render_count,
        reason = mark.reason,
        prev_visible_start = mark.prev_visible_start,
        visible_start = mark.visible_start,
        height = mark.height,
        total_lines = layout.all_lines.len(),
        changed_line = mark.changed_line,
        previous_source = ?mark.previous_source,
        current_source = ?current_source,
        "full redraw caused by {}: {previous} -> {current}", mark.reason
    );
    tracing::trace!(
        target: "tau_cli_term_raw::redraw",
        full_render_count,
        reason = mark.reason,
        prev_visible_start = mark.prev_visible_start,
        visible_start = mark.visible_start,
        height = mark.height,
        total_lines = layout.all_lines.len(),
        changed_line = mark.changed_line,
        previous_source = ?mark.previous_source,
        current_source = ?current_source,
        "full render"
    );
}

fn describe_line_source(source: Option<&LineSource>) -> String {
    match source {
        Some(LineSource::Block {
            id,
            debug_id,
            wrapped_row,
        }) => format!("block {:?} `{}` row {}", id, debug_id, wrapped_row),
        Some(LineSource::Input { wrapped_row }) => format!("input row {wrapped_row}"),
        Some(LineSource::InputScrollIndicator) => "input scroll indicator".to_owned(),
        Some(LineSource::PasteUpload) => "paste upload status".to_owned(),
        Some(LineSource::ClipboardExport) => "clipboard export status".to_owned(),
        None => "<missing>".to_owned(),
    }
}

fn viewport_start_with_cursor(
    viewport_start: usize,
    cursor_row: usize,
    total_rows: usize,
    height: usize,
) -> usize {
    let height = height.max(1);
    let max_start = total_rows.saturating_sub(height);
    let mut start = viewport_start.min(max_start);

    if cursor_row < start {
        start = cursor_row;
    } else if start + height <= cursor_row {
        start = (cursor_row + 1).saturating_sub(height);
    }

    start.min(max_start)
}

fn hidden_lines_changed(
    prev_all_lines: &[CellRow],
    all_lines: &[CellRow],
    prev_visible_start: usize,
) -> bool {
    (0..prev_visible_start).any(|idx| prev_all_lines.get(idx) != all_lines.get(idx))
}

fn full_render_replay_start(
    layout: &LayoutAll,
    plan: &ViewPlan,
    redraw_history_size: usize,
) -> usize {
    let total = plan.render_lines.len();
    let log_end = layout.log_end.min(total);
    log_end.saturating_sub(redraw_history_size)
}

fn full_render_effective_viewport_start(
    layout: &LayoutAll,
    plan: &ViewPlan,
    height: usize,
    redraw_history_size: usize,
) -> usize {
    let replay_start = full_render_replay_start(layout, plan, redraw_history_size);
    let replay_len = plan.render_lines.len().saturating_sub(replay_start);
    if height < replay_len {
        plan.render_lines.len().saturating_sub(height)
    } else {
        replay_start
    }
}

/// Full re-render: clear screen + scrollback, output the configured suffix of
/// rendered history/log rows plus the fixed tail, and position the cursor. Used
/// on resize and after invalidation. Callers should pass a no-rubber plan so a
/// full repaint drops rubber instead of preserving temporary blank space.
/// Overflow rebuilds recent terminal scrollback naturally. After rendering,
/// Screen tracks the visible viewport for subsequent differential updates.
fn full_render(
    stdout: &mut impl Write,
    screen: &mut Screen,
    layout: &LayoutAll,
    plan: &ViewPlan,
    width: usize,
    height: usize,
    redraw_history_size: usize,
) -> io::Result<()> {
    screen.set_width(width);

    let all_lines = &plan.render_lines;
    let replay_start = full_render_replay_start(layout, plan, redraw_history_size);
    let replay_lines = &all_lines[replay_start..];
    let replay_total = replay_lines.len();
    let effective_viewport_start =
        full_render_effective_viewport_start(layout, plan, height, redraw_history_size);

    with_synchronized_update(stdout, |stdout| {
        // Clear screen, home cursor, and clear scrollback. The scrollback is
        // rebuilt by replaying the capped no-rubber suffix below.
        // Disable autowrap while replaying so exact-width rows don't
        // create phantom blank rows before the explicit CRLF between
        // logical rows.
        stdout.queue(Print("\x1b[2J\x1b[H\x1b[3J\x1b[?7l"))?;

        // Output the capped logical suffix starting at the top. Overflow
        // scrolls into scrollback naturally. Short content stays at the
        // top, so the prompt sits directly under content instead of
        // being bottom-pinned by rubber.
        for (i, line) in replay_lines.iter().enumerate() {
            if 0 < i {
                stdout.queue(Print("\r\n"))?;
            }
            line.emit(stdout)?;
        }

        stdout.queue(Print("\x1b[?7h"))?;

        // After outputting, the cursor is at the last content line. When
        // content overflowed, that line is at the terminal bottom;
        // otherwise it is at its natural row below the transcript.
        let current_screen_row = if height <= replay_total {
            height - 1
        } else {
            replay_total.saturating_sub(1)
        };

        let cursor_screen_row = plan.cursor_row.saturating_sub(effective_viewport_start);

        let up = current_screen_row.saturating_sub(cursor_screen_row);
        if 0 < up {
            stdout.queue(MoveUp(up as u16))?;
        }
        stdout.queue(MoveToColumn(layout.cursor_col as u16))?;
        stdout.write_all(&plan.accessibility)?;
        Ok(())
    })?;

    // Track what's visible on the terminal so the next
    // screen.update() can diff correctly.
    let visible_end = (effective_viewport_start + height).min(plan.render_lines.len());
    let visible_lines = plan.render_lines[effective_viewport_start..visible_end].to_vec();
    let cursor_in_visible = plan.cursor_row.saturating_sub(effective_viewport_start);
    screen.reset_to(visible_lines, cursor_in_visible, layout.cursor_col);

    Ok(())
}

/// Queues one balanced synchronized-update transaction without flushing.
///
/// The closing marker is attempted even when `body` fails. If both operations
/// fail, the body error takes precedence because it identifies the first loss
/// of frame output.
fn with_synchronized_update<W, F>(writer: &mut W, body: F) -> io::Result<()>
where
    W: Write,
    F: FnOnce(&mut W) -> io::Result<()>,
{
    writer.queue(terminal::BeginSynchronizedUpdate)?;
    let body_result = body(writer);
    let end_result = writer.queue(terminal::EndSynchronizedUpdate).map(|_| ());
    body_result.and(end_result)
}

// --- Helpers ---

fn move_cursor_vertical(st: &SharedState, delta: isize, target_col: usize) -> Option<usize> {
    let width = st.terminal.width.max(1);
    let left_cols = st.editor.prompt_width(width);
    let (current_row, _) =
        buffer_position_for_byte(&st.editor.buffer, st.editor.cursor, width, left_cols);

    let target_row = current_row as isize + delta;
    if target_row < 0 {
        return None;
    }
    let target_row = target_row as usize;

    let (max_row, _) = buffer_end_position(&st.editor.buffer, width, left_cols);
    if max_row < target_row {
        return None;
    }

    Some(byte_offset_for_buffer_position(
        &st.editor.buffer,
        target_row,
        target_col,
        width,
        left_cols,
    ))
}

fn term_size() -> (usize, usize) {
    raw_term_size()
        .map(|(w, h)| (usize::from(w).max(1), usize::from(h).max(1)))
        .unwrap_or((80, 24))
}

fn raw_term_size() -> io::Result<(u16, u16)> {
    terminal::size()
}

fn resample_resize_dimension(reported: u16, actual: u16) -> u16 {
    if 0 < reported { reported } else { actual }
}

fn effective_resize_dimension(reported: u16, fallback: usize) -> usize {
    let reported = usize::from(reported);
    if 0 < reported {
        reported
    } else {
        fallback.max(1)
    }
}

fn size_event_dimension(value: usize) -> u16 {
    u16::try_from(value).unwrap_or(u16::MAX)
}

fn normalize_paste_text(text: String) -> String {
    if !text.contains('\r') {
        return text;
    }

    let mut normalized = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\r' {
            if chars.peek() == Some(&'\n') {
                chars.next();
            }
            normalized.push('\n');
        } else {
            normalized.push(ch);
        }
    }
    normalized
}

fn is_prompt_line_break(grapheme: &str) -> bool {
    matches!(grapheme, "\n" | "\r\n" | "\r")
}

fn initial_buffer_position(initial_cols: usize, width: usize) -> (usize, usize) {
    let width = width.max(1);
    (initial_cols / width, initial_cols % width)
}

fn buffer_position_for_byte(
    s: &str,
    byte_pos: usize,
    width: usize,
    initial_cols: usize,
) -> (usize, usize) {
    let width = width.max(1);
    let mut pos = initial_buffer_position(initial_cols, width);
    let mut pending_exact_wrap = initial_cols != 0 && initial_cols.is_multiple_of(width.max(1));

    for (byte, grapheme) in UnicodeSegmentation::grapheme_indices(s, true) {
        if byte_pos <= byte || byte_pos < byte + grapheme.len() {
            break;
        }
        advance_prompt_cursor_position(
            &mut pos.0,
            &mut pos.1,
            &mut pending_exact_wrap,
            grapheme,
            width,
        );
    }

    pos
}

fn advance_prompt_cursor_position(
    row: &mut usize,
    col: &mut usize,
    pending_exact_wrap: &mut bool,
    grapheme: &str,
    width: usize,
) {
    let width = width.max(1);
    if is_prompt_line_break(grapheme) {
        if *pending_exact_wrap {
            // A printable character exactly filled the previous visual row, so
            // the cursor is already at column 0 of this row. An explicit
            // newline at that byte position should consume that
            // pending wrap, not add a second blank row.
            *pending_exact_wrap = false;
        } else {
            *row += 1;
            *col = 0;
        }
        return;
    }

    *pending_exact_wrap = false;
    // Layout substitutes one cell for a glyph wider than the pane.
    let grapheme_width = display_width(grapheme).min(width);
    if 0 < *col && width < *col + grapheme_width {
        *row += 1;
        *col = 0;
    }
    *col += grapheme_width;
    if width <= *col {
        *row += *col / width;
        *col %= width;
        *pending_exact_wrap = grapheme_width != 0 && *col == 0;
    }
}

fn buffer_end_position(s: &str, width: usize, initial_cols: usize) -> (usize, usize) {
    buffer_position_for_byte(s, s.len(), width, initial_cols)
}

fn byte_offset_for_buffer_position(
    s: &str,
    target_row: usize,
    target_col: usize,
    width: usize,
    initial_cols: usize,
) -> usize {
    let mut row_col = initial_buffer_position(initial_cols, width);
    let mut pending_exact_wrap = initial_cols != 0 && initial_cols.is_multiple_of(width.max(1));

    for (byte, grapheme) in UnicodeSegmentation::grapheme_indices(s, true) {
        let (row, col) = row_col;
        if target_row < row || (target_row == row && target_col <= col) {
            return byte;
        }
        if is_prompt_line_break(grapheme) && !pending_exact_wrap && target_row == row {
            return byte;
        }

        let mut next = row_col;
        let mut next_pending_exact_wrap = pending_exact_wrap;
        advance_prompt_cursor_position(
            &mut next.0,
            &mut next.1,
            &mut next_pending_exact_wrap,
            grapheme,
            width,
        );
        if !is_prompt_line_break(grapheme)
            && (target_row < next.0 || (target_row == next.0 && target_col <= next.1))
        {
            return byte + grapheme.len();
        }
        row_col = next;
        pending_exact_wrap = next_pending_exact_wrap;
    }

    s.len()
}

fn clamp_cursor_to_grapheme_boundary(s: &str, cursor: usize) -> usize {
    let cursor = cursor.min(s.len());
    if cursor == s.len() {
        return cursor;
    }

    let mut boundary = 0;
    for (idx, _) in UnicodeSegmentation::grapheme_indices(s, true) {
        if cursor < idx {
            break;
        }
        boundary = idx;
    }
    boundary
}

fn prev_char_boundary(s: &str, pos: usize) -> usize {
    previous_grapheme_boundary(s, pos)
}

fn next_char_boundary(s: &str, pos: usize) -> usize {
    next_grapheme_boundary(s, pos)
}

#[cfg(all(test, target_os = "linux"))]
mod handoff_pty_tests;
#[cfg(test)]
mod tests;
