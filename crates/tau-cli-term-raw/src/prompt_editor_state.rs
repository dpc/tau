//! Owns prompt contents, editing history, and prompt-local viewport state.

use crate::clipboard_paste::ClipboardPaste;
use crate::modal::Modal;
use crate::{CompletionMenu, HistoryNav, PromptDraft, PromptSnapshot, StyledText};

/// Recovery and history metadata captured at the raw submission boundary.
pub(super) struct LastSubmission {
    /// Exact post-clear editor revision.
    pub(super) revision: u64,
    /// Pre-clear protection to restore if the submission is refused.
    pub(super) copy_blocked: bool,
    /// Safe history spelling when the submitted text cannot be kept verbatim.
    pub(super) history_replacement: Option<String>,
}

/// Prompt overrides installed and cleared together.
pub(super) struct ModalPrompts {
    /// Live prompt in Normal mode.
    pub(super) normal: StyledText,
    /// Live prompt in Select mode.
    pub(super) select: StyledText,
}

/// Prompt contents, editing history, and prompt-local viewport state.
pub(super) struct PromptEditorState {
    /// User-gesture clipboard acquisition owner, separate from blob
    /// uploads.
    pub(super) clipboard: ClipboardPaste,
    /// Opt-in per-paste UTF-8 threshold for the application upload handler.
    pub(super) paste_upload_threshold: Option<usize>,
    /// Paste transaction holding the editor unchanged.
    pub(super) pending_paste: Option<crate::pending_paste::PendingPaste>,
    /// Monotonically increasing attempt identity for late-result rejection.
    pub(super) next_paste_id: u64,
    /// Prompt rendered to the left of the editable input.
    pub(super) left_prompt: StyledText,
    /// Paired overrides for Helix Normal and Select modes.
    pub(super) modal_prompts: Option<ModalPrompts>,
    /// Prompt rendered at the right edge of the terminal.
    pub(super) right_prompt: StyledText,
    /// Placeholder rendered while the editable input is empty.
    pub(super) input_placeholder: StyledText,
    /// Fallback background for unstyled columns of the live input element.
    pub(super) input_background: Option<crate::Color>,
    /// Highlight for selected text; its background also identifies Select mode.
    pub(super) selection_style: Option<crate::Style>,
    /// Transient selection, command parser and attachment-local register.
    pub(super) modal: Modal,
    /// Application projection for prompts that cannot be kept verbatim.
    pub(super) sensitive_prompt_redactor: Option<fn(&str) -> Option<String>>,
    /// Current editable input.
    pub(super) buffer: String,
    /// Application bindings that cannot change the editor or input target.
    pub(super) display_actions: &'static [&'static str],
    /// Monotonic revision advanced before every potential raw edit and
    /// every external buffer replacement.
    pub(super) revision: u64,
    /// Generation guarding asynchronous completion refreshes against stale
    /// input interactions.
    pub(super) completion_generation: u64,
    /// Interaction in which a preview was asynchronously restored.
    pub(super) retired_preview: Option<u64>,
    /// Recovery and history metadata for the latest line.
    pub(super) last_submission: Option<LastSubmission>,
    /// Byte offset of the input cursor.
    pub(super) cursor: usize,
    /// Visual column the cursor "wants" to be on for vertical motion
    /// (Up/Down within the buffer and across history). Lazily set on
    /// the first vertical motion after a horizontal motion or edit,
    /// then preserved across consecutive vertical motions so jumping
    /// over short or empty lines doesn't permanently truncate the
    /// column. Cleared by any cursor change that isn't a vertical
    /// motion.
    pub(super) sticky_col: Option<usize>,
    /// Bounded newest suffix of submitted lines. Each entry carries its own
    /// undo/redo stacks so history navigation can preserve draft-local
    /// editing state.
    pub(super) input_history: Vec<PromptDraft>,
    /// Undo snapshots for the current editable input.
    pub(super) current_undo: Vec<PromptSnapshot>,
    /// Redo snapshots for the current editable input.
    pub(super) current_redo: Vec<PromptSnapshot>,
    /// Active history navigation, if any. Independent of `completion`.
    pub(super) history_nav: Option<HistoryNav>,
    /// Source history entry edited by the most recently submitted line.
    pub(super) last_submitted_recalled_source: Option<usize>,
    /// Whether the most recently submitted line survived history retention.
    pub(super) last_submitted_input_retained: bool,
    /// Active completion menu, if any. Independent of `history_nav`.
    pub(super) completion: Option<CompletionMenu>,
    /// First visual input row rendered in the prompt-local capped viewport.
    /// This is independent of terminal scrollback/history viewporting; plain
    /// Up/Down can adjust it before falling through to prompt history.
    pub(super) input_viewport_start: usize,
    /// Whether to show a compact indicator when prompt input rows are hidden.
    pub(super) show_prompt_scroll_indicator: bool,
    /// Whether an empty-prompt Ctrl-C has armed cancel for a second press.
    pub(super) ctrl_c_cancel_armed: bool,
}

impl PromptEditorState {
    /// Projects a submitted line before any history owner retains it.
    pub(super) fn submitted_history_replacement(&self) -> Option<String> {
        let redact = self.sensitive_prompt_redactor?;
        redact(&self.buffer).or_else(|| self.modal.copy_blocked.then(|| "<redacted>".to_owned()))
    }

    /// Checks both inputs and the effect of inserting the paste at the cursor.
    pub(super) fn is_sensitive_paste(&self, text: &str) -> bool {
        self.sensitive_prompt_redactor.is_some_and(|redact| {
            let (before, after) = self.buffer.split_at(self.cursor);
            redact(&self.buffer).is_some()
                || redact(text).is_some()
                || redact(&paste_prefix([before, text, after])).is_some()
        })
    }

    /// A redacted draft drops snapshots; an edited-away prefix must not let
    /// a protected draft or its snapshots into navigation history.
    pub(super) fn history_projection(
        &self,
        draft: impl FnOnce() -> PromptDraft,
    ) -> Option<PromptDraft> {
        if let Some(redact) = self.sensitive_prompt_redactor {
            if let Some(safe) = redact(&self.buffer) {
                return Some(PromptDraft::submitted(safe));
            }
            if self.modal.copy_blocked {
                return None;
            }
        }
        Some(draft())
    }

    /// Creates an empty editor with the supplied left prompt.
    pub(super) fn new(left_prompt: StyledText) -> Self {
        Self {
            clipboard: ClipboardPaste::default(),
            paste_upload_threshold: None,
            pending_paste: None,
            next_paste_id: 0,
            left_prompt,
            modal_prompts: None,
            right_prompt: StyledText::new(),
            input_placeholder: StyledText::new(),
            input_background: None,
            selection_style: None,
            modal: Modal::default(),
            sensitive_prompt_redactor: None,
            buffer: String::new(),
            display_actions: &[],
            revision: 0,
            completion_generation: 0,
            retired_preview: None,
            last_submission: None,
            cursor: 0,
            sticky_col: None,
            input_history: Vec::new(),
            current_undo: Vec::new(),
            current_redo: Vec::new(),
            history_nav: None,
            last_submitted_recalled_source: None,
            last_submitted_input_retained: false,
            completion: None,
            input_viewport_start: 0,
            show_prompt_scroll_indicator: true,
            ctrl_c_cancel_armed: false,
        }
    }
}

/// Collects up to five complete leading tokens, with at most 64 UTF-8 bytes
/// per token, without allocating the full splice. Whitespace separates tokens
/// across the whole splice, not at segment boundaries.
fn paste_prefix(segments: [&str; 3]) -> String {
    let mut prefix = String::new();
    let mut tokens = 0;
    let mut start = 0;
    for ch in segments.into_iter().flat_map(str::chars) {
        if ch.is_whitespace() {
            if prefix.len() == start {
                continue;
            }
            tokens += 1;
            if tokens == 5 {
                break;
            }
            prefix.push(' ');
            start = prefix.len();
        } else if prefix.len() - start + ch.len_utf8() > 64 {
            // Keep preceding tokens but never pass a truncated token as a
            // match.
            prefix.truncate(start);
            break;
        } else {
            prefix.push(ch);
        }
    }
    prefix
}
