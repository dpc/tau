//! Experimental read-only OSC 508 (draft 0.3.19, plus optional session key).
//! Input stays with the regular event pump. Only the redraw owner publishes
//! trees; no separate tty reader/writer or action modes.

use std::fmt::Write as _;
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use serde_json::json;

use crate::{BlockId, Cell, LineSource, RawEvent, TailLayout};

/// One visible completion option, captured while styling its row.
#[derive(PartialEq, Eq)]
pub struct CompletionOption {
    /// Index in the unscrolled candidate list.
    pub index: usize,
    /// Fitted single-line label, not the text accepting it would insert.
    pub label: String,
    /// First label column.
    pub column: usize,
    /// Label width in cells.
    pub width: usize,
    /// Whether this candidate is previewed.
    pub selected: bool,
}

#[derive(Default, PartialEq, Eq)]
enum Phase {
    #[default]
    Start,
    Query,
    Enable,
    Enabled,
    Unsupported,
    Draining(Instant),
}

#[derive(Default)]
pub(super) struct Session {
    /// Only the redraw owner transitions into Query and Enabled.
    phase: Phase,
    /// Outstanding DA1 replies, including the initial detection fence.
    fences: usize,
    /// Capabilities accepted, with optional draft 0.3.25 key suffix.
    key: Option<String>,
    /// Active demand generation. Idle suspends publication.
    wanted: bool,
    /// Every demand invalidates the cached tree, even on unchanged screens.
    generation: u64,
    /// Published atomically with its block, including the fitting width.
    menu: Option<(BlockId, usize, Arc<[CompletionOption]>)>,
}

impl Session {
    pub(super) fn set_menu(&mut self, id: BlockId, width: usize, mut rows: Vec<CompletionOption>) {
        // Filenames may contain tabs and other controls. Match the
        // renderer's printable cells rather than dropping the option.
        for row in &mut rows {
            if row.label.contains(char::is_control) {
                row.label = row.label.chars().map(|ch| Cell::plain(ch).ch).collect();
            }
        }
        self.menu = Some((id, width, rows.into()));
    }

    pub(super) fn remove(&mut self, id: BlockId) {
        if self.menu.as_ref().is_some_and(|menu| menu.0 == id) {
            self.menu = None;
        }
    }

    pub(super) fn control(&mut self) -> &'static [u8] {
        match self.phase {
            Phase::Start => {
                self.phase = Phase::Query;
                self.fences += 1;
                b"\x1b[?2508$p\x1b[c"
            }
            Phase::Enable => {
                self.phase = Phase::Enabled;
                b"\x1b[?2508h"
            }
            _ => b"",
        }
    }

    /// Returns whether the output owner needs to wake.
    pub(super) fn receive(&mut self, event: &RawEvent) -> bool {
        match event {
            RawEvent::PrimaryDeviceAttributes => {
                self.fences = self.fences.saturating_sub(1);
                if self.phase == Phase::Query {
                    self.phase = Phase::Unsupported;
                }
            }
            RawEvent::AccessibilityMode(supported) if self.phase == Phase::Query => {
                self.phase = if *supported {
                    Phase::Enable
                } else {
                    Phase::Unsupported
                };
                return *supported;
            }
            RawEvent::Accessibility(params) if self.phase == Phase::Enabled => {
                match params.as_slice() {
                    // Always stay within the mandated minima (§13).
                    [1, version, chunk, message, nodes, _, rest @ ..]
                        if *version >= 1 && *chunk >= 4 && *message >= 256 && *nodes >= 2000 =>
                    {
                        self.key = Some(match rest {
                            [a, b, c, ..] if *a != 0 && *b != 0 && *c != 0 => {
                                format!(":k={a}.{b}.{c}")
                            }
                            _ => String::new(),
                        });
                        return self.wanted;
                    }
                    [2, ..] => {
                        self.wanted = true;
                        self.generation += 1;
                        return self.key.is_some();
                    }
                    [3, ..] => self.wanted = false,
                    _ => {}
                }
            }
            _ => {}
        }
        false
    }

    pub(super) fn resume(&mut self) {
        self.phase = Phase::Start;
        self.fences = 0;
    }

    pub(super) fn reset_request(&self) -> &'static [u8] {
        match self.phase {
            Phase::Start | Phase::Draining(_) => b"",
            Phase::Enabled => b"\x1b[?2508l\x1b[c",
            _ => b"\x1b[c",
        }
    }

    pub(super) fn stopped(&mut self) {
        self.phase = Phase::Draining(Instant::now() + Duration::from_secs(1));
        self.key = None;
        self.wanted = false;
        self.fences += 1;
    }

    pub(super) fn draining(&self) -> bool {
        matches!(self.phase, Phase::Draining(until) if self.fences != 0 && Instant::now() < until)
    }

    /// Only the ordinary input loop can restart a failed handoff. A
    /// retry while DA1 is outstanding inherits the original deadline.
    pub(super) fn recover(&mut self) -> bool {
        if matches!(self.phase, Phase::Draining(_)) && !self.draining() {
            self.resume();
            return true;
        }
        false
    }

    pub(super) fn capture(&self, tail: &TailLayout, history: usize, width: usize) -> Option<Frame> {
        if !self.wanted {
            return None;
        }
        let key = self.key.clone()?;
        // Both planners keep the cursor visible. Everything from that row
        // down is fixed tail, so neither history replay nor rubber can
        // change a menu offset relative to the cursor.
        let cursor = tail.cursor_row - history;
        let menu = self.menu.as_ref().and_then(|(id, fitted, rows)| {
            if *fitted != width {
                return None; // resize before the high-level refit
            }
            let sources = &tail.sources[cursor..];
            let belongs = |line: &LineSource| matches!(line, LineSource::Block { id: block, .. } if block == id);
            let first = sources.iter().position(belongs)?;
            let count = sources[first..].iter().take_while(|line| belongs(line)).count();
            (count == rows.len()).then(|| (first, Arc::clone(rows)))
        });
        Some(Frame {
            generation: self.generation,
            key,
            width,
            menu,
        })
    }
}

#[derive(PartialEq, Eq)]
pub(super) struct Frame {
    /// Demand forces a new full update even without a visual change.
    generation: u64,
    /// Header suffix supplied by the session.
    key: String,
    /// Screen width used for fitting.
    width: usize,
    /// Menu offset from the cursor and corresponding visible options.
    menu: Option<(usize, Arc<[CompletionOption]>)>,
}

#[derive(Default)]
pub(super) struct Publisher {
    /// Last frame with its physical cursor anchor and viewport height.
    last: Option<(Arc<Frame>, usize, usize)>,
    /// Monotonic tree sequence and chunk id.
    seq: u64,
}

impl Publisher {
    pub(super) fn update(
        &mut self,
        frame: Option<&Arc<Frame>>,
        cursor: usize,
        height: usize,
        repaint: bool,
    ) -> Vec<u8> {
        let Some(frame) = frame else {
            return Vec::new();
        };
        let next = (Arc::clone(frame), cursor, height);
        if !repaint && self.last.as_ref() == Some(&next) {
            return Vec::new();
        }
        self.last = Some(next);
        self.seq += 1;
        let payload = frame.payload(self.seq, height.saturating_sub(cursor));
        let encoded = STANDARD.encode(payload);
        let mut output = Vec::new();
        // Multiple of four with space for the entire header inside 4 KiB.
        let chunks = encoded.as_bytes().chunks(4000);
        let count = chunks.len();
        for (n, chunk) in chunks.enumerate() {
            let mut header = format!("\x1b]508;t=update:f=1{}", frame.key);
            if 1 < count {
                let _ = write!(&mut header, ":i={}:n={n}", self.seq);
                if n + 1 < count {
                    header.push_str(":m=1");
                }
            }
            output.extend_from_slice(header.as_bytes());
            output.push(b';');
            output.extend_from_slice(chunk);
            output.extend_from_slice(b"\x1b\\");
        }
        output
    }
}

impl Frame {
    fn payload(&self, seq: u64, available: usize) -> String {
        let mut options = Vec::new();
        let mut ids = Vec::new();
        let mut focus = 1;
        let mut rows = 1;
        let mut first = 0;
        if let Some((start, menu)) = &self.menu {
            first = *start;
            // Reserve two nodes for prompt and listbox, and 32 KiB for
            // their JSON, 1998 decimal child IDs, and separators.
            let mut budget = 224 * 1024;
            for (offset, item) in menu
                .iter()
                .take(available.saturating_sub(first).min(1998))
                .enumerate()
            {
                let Some(id) = u32::try_from(item.index)
                    .ok()
                    .and_then(|i| i.checked_add(3))
                else {
                    continue;
                };
                if item.width == 0
                    || item.width > self.width.saturating_sub(item.column)
                    || item.label.len() > 1024
                {
                    continue;
                }
                let row = first + offset;
                let option = json!({"id":id, "role":"option","label":item.label,
                    "selected":item.selected,"bounds":[item.column,row,item.width,1]});
                let len = option.to_string().len();
                if budget < len {
                    break;
                }
                budget -= len;
                if item.selected {
                    focus = id;
                }
                options.push(option);
                ids.push(id);
                rows = row + 1;
            }
        }
        let mut children = Vec::new();
        if !ids.is_empty() {
            options.push(json!({"id":2,"role":"listbox","label":"Completions",
                "children":ids,"bounds":[0,first,self.width,rows-first]}));
            children.push(2);
        }
        options.push(
            json!({"id":1,"role":"group","label":"Prompt","children":children,
            "bounds":[0,0,self.width,1]}),
        );
        json!({"seq":seq,"full":true,"root":1,"focus":focus,"name":"Tau",
            "presentation":"supplement","region":{"rows":rows,"cursor":0},"nodes":options})
        .to_string()
    }
}
