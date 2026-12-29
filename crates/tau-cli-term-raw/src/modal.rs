//! Single-selection, edge-based editing. The ordinary prompt cursor is always
//! the head; only this attachment knows the other edge and the register.

mod motion;

use std::ops::Range;

use unicode_segmentation::UnicodeSegmentation;

use crate::{
    Color, Event, KeyCode, PromptEditorState, SharedState, Span, Style, StyledText, Term,
    clamp_cursor_to_grapheme_boundary, move_cursor_vertical, next_grapheme_boundary,
};

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Mode {
    #[default]
    Disabled,
    Insert,
    Normal,
    Select,
}

/// Transient prompt editing state, outside drafts and undo snapshots.
#[derive(Default)]
pub(super) struct Modal {
    /// Current interpretation of unbound keys.
    mode: Mode,
    /// Grapheme edge opposite the prompt cursor.
    anchor: usize,
    /// Zero distinguishes bare `gg` from a numbered line jump.
    count: usize,
    /// Pending find, replace or goto command.
    prefix: Option<char>,
    /// Last yanked or deleted fragment.
    register: String,
    /// Once the application rejects a draft, editing away its prefix must
    /// not allow copying the remaining private arguments.
    pub(super) copy_blocked: bool,
    /// Application policy for retaining a fragment from the pre-edit buffer.
    allow_copy: Option<fn(&str) -> bool>,
}

impl PromptEditorState {
    pub(super) fn completions_enabled(&self) -> bool {
        matches!(self.modal.mode, Mode::Disabled | Mode::Insert)
    }

    /// Selects the same prompt for layout and drawing.
    fn active_left_prompt(&self) -> &StyledText {
        match self.modal.mode {
            Mode::Normal => self.normal_left_prompt.as_ref(),
            Mode::Select => self.select_left_prompt.as_ref(),
            Mode::Disabled | Mode::Insert => None,
        }
        .unwrap_or(&self.left_prompt)
    }

    pub(super) fn prompt_width(&self, width: usize) -> usize {
        let prompt = self.active_left_prompt();
        if !self.modal.enabled() {
            return prompt.char_count();
        }
        // A wide grapheme may leave an unused cell before wrapping. Carry
        // that gap into the buffer origin, including an exact marker wrap.
        let prefix: String = prompt.spans().iter().map(|s| s.text.as_str()).collect();
        let (row, col) = crate::buffer_end_position(&prefix, width, 0);
        row * width + col
    }

    /// Apply mode styling to the active role-styled marker.
    pub(super) fn styled_prompt(&self) -> StyledText {
        let mut prompt = self.active_left_prompt().clone();
        if !self.modal.enabled() {
            return prompt;
        }
        let range = self.modal.range(self.cursor);
        // A newline-only selection has no cells of its own to highlight.
        let newlines = !range.is_empty()
            && self.buffer[range]
                .graphemes(true)
                .all(crate::is_prompt_line_break);
        for span in prompt.spans_mut() {
            let style = &mut span.style;
            style.bold = self.modal.mode == Mode::Insert;
            if self.modal.mode == Mode::Normal {
                style.fg = Some(Color::Cyan);
            } else if self.modal.mode == Mode::Select {
                if let Some(color) = self.selection_style.and_then(|s| s.bg) {
                    style.fg = Some(color);
                } else {
                    style.underline = true;
                }
            }
            style.strikethrough |= newlines;
        }
        prompt
    }

    pub(super) fn observe_register_policy(&mut self) {
        if !self.modal.copy_blocked
            && (self
                .modal
                .allow_copy
                .is_some_and(|allow| !allow(&self.buffer))
                || self
                    .sensitive_prompt_redactor
                    .is_some_and(|redact| redact(&self.buffer).is_some()))
        {
            self.modal.copy_blocked = true;
            self.modal.register.clear();
        }
    }

    pub(super) fn append_buffer(&self, content: &mut StyledText) {
        let range = self.modal.range(self.cursor);
        if !self.modal.enabled() || range.is_empty() {
            content.push(Span::plain(&self.buffer));
            return;
        };
        content.push(Span::plain(&self.buffer[..range.start]));
        content.push(Span::new(
            &self.buffer[range.clone()],
            self.selection_style
                .unwrap_or_else(|| Style::default().bold().underline()),
        ));
        content.push(Span::plain(&self.buffer[range.end..]));
    }
}

impl crate::TermHandle {
    /// Switches prompt editing in place, starting in Insert when enabling
    /// Helix.
    pub fn set_helix_dpc(&self, enabled: bool) {
        let mut st = self.lock();
        if st.editor.modal.enabled() == enabled {
            return;
        }
        if !st.dismiss_completion() {
            st.advance_completion_generation();
        }
        st.editor.modal.set_enabled(enabled);
        let head = st.editor.cursor;
        st.write_cursor(head);
        drop(st);
        self.redraw();
    }

    /// Checks the entire prompt before retaining a fragment in the modal
    /// register. The predicate runs under the editor lock and must be pure and
    /// nonblocking.
    pub fn set_prompt_register_policy(&self, allow_copy: fn(&str) -> bool) {
        let mut st = self.lock();
        st.editor.modal.allow_copy = Some(allow_copy);
        st.editor.observe_register_policy();
    }

    /// Redacts matching drafts in navigation history, protects them from modal
    /// copying, and rejects large pastes that match or form a protected prompt.
    /// Paste splice checks pass up to five complete leading tokens of up to 64
    /// UTF-8 bytes each, joined with spaces. The callback runs under the editor
    /// lock and must be pure and nonblocking.
    pub fn set_sensitive_prompt_policy(&self, redact: fn(&str) -> Option<String>) {
        let mut st = self.lock();
        st.editor.sensitive_prompt_redactor = Some(redact);
        st.editor.observe_register_policy();
    }
}

impl Term {
    /// `None` delegates to Tau; a consumed motion needs only the raw redraw.
    pub(super) fn modal_key(&self, key: KeyCode, alt: bool) -> Option<Option<Event>> {
        if !matches!(
            key,
            KeyCode::Char(_)
                | KeyCode::Left
                | KeyCode::Right
                | KeyCode::Up
                | KeyCode::Down
                | KeyCode::Home
                | KeyCode::End
        ) {
            return None;
        }
        let mut st = self.handle.lock();
        if st.editor.completions_enabled() {
            return None;
        }
        let mode = st.editor.modal.mode;
        let changed = match key {
            KeyCode::Char(ch) if !alt => st.modal_input(ch),
            KeyCode::Char(';') => {
                let old = st.editor.cursor;
                let head = st.editor.modal.anchor;
                st.editor.modal.reset(old, false);
                st.write_selection_head(head);
                false
            }
            _ => {
                st.modal_cursor_key(key);
                false
            }
        };
        if st.editor.modal.mode != mode {
            st.refresh_modal_prompt_geometry();
        }
        Some(changed.then_some(Event::BufferChanged))
    }

    pub(super) fn modal_cursor(&self, key: KeyCode) -> bool {
        if self.modal_key(key, false).is_none() {
            return false;
        }
        self.handle.redraw();
        true
    }
}

impl Modal {
    pub(super) fn enabled(&self) -> bool {
        self.mode != Mode::Disabled
    }

    pub(super) fn set_enabled(&mut self, enabled: bool) {
        self.mode = if enabled {
            Mode::Insert
        } else {
            Mode::Disabled
        };
    }

    pub(super) fn reset(&mut self, head: usize, fresh: bool) {
        self.anchor = head;
        self.count = 0;
        self.prefix = None;
        if fresh && self.enabled() {
            self.mode = Mode::Insert;
        }
    }

    pub(super) fn escape(&mut self) -> bool {
        if self.prefix.take().is_some() || self.count != 0 {
            self.count = 0;
        } else if self.enabled() && self.mode != Mode::Normal {
            self.mode = Mode::Normal;
        } else {
            return false;
        }
        true
    }

    fn range(&self, head: usize) -> Range<usize> {
        self.anchor.min(head)..self.anchor.max(head)
    }
}

impl SharedState {
    /// Recomputes the cursor viewport when a mode change can move the buffer
    /// origin.
    pub(super) fn refresh_modal_prompt_geometry(&mut self) {
        self.editor.sticky_col = None;
        self.ensure_input_cursor_visible();
    }

    fn destination(&mut self, pos: usize, relocate: bool) {
        if self.editor.modal.mode != Mode::Select {
            self.editor.modal.anchor = if relocate { pos } else { self.editor.cursor };
        }
        self.write_selection_head(pos);
    }

    fn vertical(&mut self, down: bool, count: usize) {
        let col = self.vertical_target_col();
        let row = self.visual_cursor_position().0;
        let steps = if down {
            self.last_visual_row().saturating_sub(row)
        } else {
            row
        }
        .min(count) as isize;
        let delta = if down { steps } else { -steps };
        let pos = if steps == 0 {
            self.editor.cursor
        } else {
            move_cursor_vertical(self, delta, col).unwrap_or(self.editor.cursor)
        };
        if self.editor.modal.mode != Mode::Select {
            self.editor.modal.anchor = pos;
        }
        self.write_selection_head_keep_sticky(pos);
    }

    fn modal_cursor_key(&mut self, key: KeyCode) {
        self.editor.modal.prefix = None;
        let count = std::mem::take(&mut self.editor.modal.count).max(1);
        match key {
            KeyCode::Left => self.horizontal('h', count),
            KeyCode::Right => self.horizontal('l', count),
            KeyCode::Up | KeyCode::Down => self.vertical(key == KeyCode::Down, count),
            KeyCode::Home => self.destination(
                motion::line_start(&self.editor.buffer, self.editor.cursor),
                false,
            ),
            KeyCode::End => self.destination(
                motion::line_end(&self.editor.buffer, self.editor.cursor),
                false,
            ),
            _ => {}
        }
    }

    fn horizontal(&mut self, key: char, count: usize) {
        let pos = motion::horizontal(&self.editor.buffer, self.editor.cursor, key, count);
        self.destination(pos, false);
    }

    fn modal_input(&mut self, key: char) -> bool {
        let count = std::mem::take(&mut self.editor.modal.count);
        if let Some(prefix) = self.editor.modal.prefix.take() {
            if prefix == 'r' {
                return self.operate(prefix, Some(key));
            }
            let text = &self.editor.buffer;
            let head = self.editor.cursor;
            let target = if prefix == 'g' {
                motion::goto(text, head, key, count)
            } else {
                motion::find(text, head, prefix, key, count.max(1)).map(|pos| (pos, false))
            };
            if let Some((pos, relocate)) = target {
                self.destination(pos, relocate);
            }
        } else if let Some(digit) = key.to_digit(10) {
            self.editor.modal.count = (count * 10 + digit as usize).min(9999);
        } else if matches!(key, 'g' | 'f' | 'F' | 't' | 'T' | 'r') {
            self.editor.modal.prefix = Some(key);
            self.editor.modal.count = count;
        } else {
            return self.command(key, count.max(1));
        }
        false
    }

    fn command(&mut self, key: char, count: usize) -> bool {
        let head = self.editor.cursor;
        match key {
            'h' | 'l' | 'w' | 'W' | 'e' | 'E' | 'b' | 'B' => self.horizontal(key, count),
            'j' | 'k' => self.vertical(key == 'j', count),
            'v' if self.editor.modal.mode == Mode::Select => self.editor.modal.mode = Mode::Normal,
            'v' => {
                self.editor.modal.anchor = head;
                self.editor.modal.mode = Mode::Select;
            }
            ';' => self.editor.modal.anchor = head,
            'i' | 'a' | 'I' | 'A' => {
                let pos = match key {
                    'I' => motion::first_text(&self.editor.buffer, head)
                        .unwrap_or_else(|| motion::line_start(&self.editor.buffer, head)),
                    'A' => motion::line_end(&self.editor.buffer, head),
                    _ => head,
                };
                self.editor.modal.reset(pos, true);
                self.write_selection_head(pos);
            }
            'x' => {
                let range =
                    motion::full_lines(&self.editor.buffer, self.editor.modal.range(head), count);
                self.select(range, false);
            }
            '%' => self.select(0..self.editor.buffer.len(), false),
            'd' | 'c' | 'y' => return self.operate(key, None),
            'p' | 'P' => return self.paste(count),
            'u' | 'U' => {
                let changed = if key == 'u' { self.undo() } else { self.redo() };
                if changed {
                    self.editor.modal.mode = Mode::Normal;
                }
                return changed;
            }
            _ => {}
        }
        false
    }

    fn select(&mut self, range: Range<usize>, backward: bool) {
        let (anchor, head) = if backward {
            (range.end, range.start)
        } else {
            (range.start, range.end)
        };
        self.editor.modal.anchor = anchor;
        self.write_selection_head(head);
    }

    fn operate(&mut self, key: char, replacement: Option<char>) -> bool {
        let head = self.editor.cursor;
        let mut range = self.editor.modal.range(head);
        let text = &self.editor.buffer;
        if range.is_empty() {
            range.end = next_grapheme_boundary(text, head);
        }
        if range.is_empty() {
            return false;
        }
        self.editor.modal.mode = Mode::Normal;
        let fragment = &text[range.clone()];
        if let Some(ch) = replacement {
            let value = ch.to_string().repeat(fragment.graphemes(true).count());
            self.splice(range, &value, self.editor.modal.anchor != head);
            return true;
        }
        if !self.editor.modal.copy_blocked {
            self.editor.modal.register = fragment.to_owned();
        }
        if key == 'y' {
            return false;
        }
        let mut value = "";
        if key == 'c' {
            self.editor.modal.mode = Mode::Insert;
            if fragment.contains(['\n', '\r'])
                && motion::line_start(text, range.start) == range.start
                && (fragment.ends_with(['\n', '\r']) || range.end == text.len())
            {
                value = if fragment.contains("\r\n") {
                    "\r\n"
                } else {
                    "\n"
                };
            }
        }
        self.splice(range, value, false);
        true
    }

    fn paste(&mut self, count: usize) -> bool {
        if self.editor.modal.register.is_empty()
            || (1 < count
                && crate::INPUT_HISTORY_MAX_BYTES / count < self.editor.modal.register.len())
        {
            return false;
        }
        let mut pos = self.editor.cursor;
        if self.editor.modal.register.ends_with(['\n', '\r']) {
            pos = motion::line_start(&self.editor.buffer, pos);
        }
        self.editor.modal.mode = Mode::Normal;
        self.splice(pos..pos, &self.editor.modal.register.repeat(count), true);
        true
    }

    // Re-segment both edges: combining marks, ZWJ and regional indicators
    // can change the graphemes on either side of an edit.
    fn splice(&mut self, range: Range<usize>, value: &str, select: bool) {
        let backward = self.editor.cursor < self.editor.modal.anchor;
        self.record_undo();
        let start = range.start;
        let text = &mut self.editor.buffer;
        text.replace_range(range, value);
        let left = clamp_cursor_to_grapheme_boundary(text, start);
        let right = if select {
            next_grapheme_boundary(text, start + value.len() - 1)
        } else {
            left
        };
        self.select(left..right, backward);
        self.finish_buffer_edit();
    }
}

#[cfg(test)]
mod tests;
