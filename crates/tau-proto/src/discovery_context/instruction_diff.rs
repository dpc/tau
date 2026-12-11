//! Frozen shorter projections for instruction updates.

use serde::{Deserialize, Serialize};
use similar::TextDiff;

use super::{DiscoveryContextItem, render_instruction};

/// A complete unified diff relative to a reconstructible prior delivery.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct DiscoveryInstructionDiff {
    /// The version the model must already have in its context.
    pub base_version: String,
    /// Complete line hunks without file headers; the envelope names the file.
    pub body: String,
}

impl DiscoveryInstructionDiff {
    /// Return a diff only if it is shorter than the full replacement envelope.
    #[must_use]
    pub fn shorter_than_replacement(
        old: &DiscoveryContextItem,
        new: &DiscoveryContextItem,
    ) -> Option<Self> {
        let path = new.identity.strip_prefix("agents:")?;
        if new.content.is_empty() {
            return None;
        }
        // Bound worst-case Myers work deterministically on newline-delimited
        // tokens. Never use a wall-clock cutoff in a replayable projection.
        let old_lines = old.content.split_inclusive('\n').count();
        let new_lines = new.content.split_inclusive('\n').count();
        if old_lines.saturating_add(new_lines) > 8_192
            || old_lines.saturating_mul(new_lines) > 4_194_304
        {
            return None;
        }
        let old_rows: Vec<_> = old.content.split_inclusive('\n').collect();
        let new_rows: Vec<_> = new.content.split_inclusive('\n').collect();
        let body = TextDiff::configure()
            .newline_terminated(true)
            .diff_slices(&old_rows, &new_rows)
            .unified_diff()
            .context_radius(1)
            .to_string();
        if body.is_empty()
            || render_instruction(new, path, Some(&body), true, true).len()
                >= render_instruction(new, path, Some(&new.content), true, false).len()
        {
            return None;
        }
        Some(Self {
            base_version: old.version.clone(),
            body,
        })
    }
}
