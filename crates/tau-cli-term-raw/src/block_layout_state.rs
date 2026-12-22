//! Owns rendered output blocks and their placement around the prompt.

use std::cell::RefCell;
use std::collections::HashMap;

use crate::terminal_history_generation::TerminalHistoryGeneration;
use crate::{BlockId, CellRow, OutputBlock, StyledBlock};

/// Previous frame's immutable rows for one active position. Only content
/// and width affect layout; source labels are rebuilt from current IDs.
pub(super) struct ActiveLayout {
    /// Keep only rendered values. Deferred closures must retire outside
    /// the shared state lock, never when a cache entry is evicted.
    pub(super) block: StyledBlock,
    /// Terminal width used for wrapping.
    pub(super) width: usize,
    /// Shared buffers for the physical terminal rows.
    pub(super) rows: Vec<CellRow>,
}

/// Rendered output blocks and their placement around the prompt.
pub(super) struct BlockLayoutState {
    /// Central block storage.
    pub(super) blocks: HashMap<BlockId, OutputBlock>,
    /// Human-readable labels for diagnostics.
    pub(super) block_debug_ids: HashMap<BlockId, String>,
    /// Next auto-increment id.
    pub(super) next_id: u64,
    /// Persistent output — append-only ordered list of block ids.
    pub(super) history: Vec<BlockId>,
    /// Reference count of block ids present in `history`.
    pub(super) history_refs: HashMap<BlockId, usize>,
    /// Bumped whenever persistent history content, order, or layout changes.
    pub(super) history_generation: TerminalHistoryGeneration,
    /// Earliest history entry changed since the redraw cache last refreshed.
    pub(super) history_dirty_from: Option<usize>,
    /// Number of history entries inspected by removal in test builds.
    #[cfg(test)]
    pub(super) history_removal_scan_entries: usize,
    /// Mutable blocks above the prompt (can be reordered).
    pub(super) above_active: Vec<BlockId>,
    /// Scratch space local to the terminal, outside transcript snapshots.
    pub(super) active_layout: RefCell<Vec<ActiveLayout>>,
    /// Blocks pinned right above the prompt.
    pub(super) above_sticky: Vec<BlockId>,
    /// Blocks rendered immediately below the input line (e.g. completion
    /// menus), between the prompt and `below`.
    pub(super) suggestions: Vec<BlockId>,
    /// Blocks rendered below suggestions.
    pub(super) below: Vec<BlockId>,
}

impl BlockLayoutState {
    /// Creates empty block storage and placement zones.
    pub(super) fn new() -> Self {
        Self {
            blocks: HashMap::new(),
            block_debug_ids: HashMap::new(),
            next_id: 0,
            history: Vec::new(),
            history_refs: HashMap::new(),
            history_generation: TerminalHistoryGeneration::default(),
            history_dirty_from: None,
            #[cfg(test)]
            history_removal_scan_entries: 0,
            above_active: Vec::new(),
            active_layout: RefCell::default(),
            above_sticky: Vec::new(),
            suggestions: Vec::new(),
            below: Vec::new(),
        }
    }
}
