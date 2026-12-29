//! Session admission must never need another copy of the whole replay window.

use super::PersistedSessionEvent;
use crate::semantic_persistence::fold_memory::vec_growth;

/// Keep recovered storage intact. Live growth moves only small chunk
/// descriptors, not every historical event (including the large inline Event
/// enum).
#[derive(Clone, Debug, Default)]
pub(super) struct EventHistory {
    /// The recovered prefix, if any, followed by bounded live segments.
    segments: Vec<Vec<PersistedSessionEvent>>,
}

const SEGMENT: usize = 64;

impl From<Vec<PersistedSessionEvent>> for EventHistory {
    fn from(prefix: Vec<PersistedSessionEvent>) -> Self {
        Self {
            segments: vec![prefix],
        }
    }
}

impl EventHistory {
    fn needs_segment(&self) -> bool {
        self.segments.last().is_none_or(|s| s.len() == s.capacity())
    }

    /// Charge exactly one fixed allocation plus conservative directory growth.
    pub(super) fn append_charge(&self) -> usize {
        if self.needs_segment() {
            vec_growth(&self.segments, 1)
                .saturating_add(SEGMENT * size_of::<PersistedSessionEvent>())
        } else {
            0
        }
    }

    /// Append after the matching capacity admission.
    pub(super) fn push(&mut self, event: PersistedSessionEvent) {
        if self.needs_segment() {
            self.segments.push(Vec::with_capacity(SEGMENT));
        }
        self.segments
            .last_mut()
            .expect("segment installed")
            .push(event);
    }

    /// Borrow all visible records in sequence order.
    pub(super) fn iter(&self) -> impl DoubleEndedIterator<Item = &PersistedSessionEvent> + Clone {
        self.segments.iter().flatten()
    }

    /// Copy into one allocation only for callers requesting owned replay.
    pub(super) fn snapshot(&self) -> Vec<PersistedSessionEvent> {
        let mut records = Vec::with_capacity(self.segments.iter().map(Vec::len).sum());
        records.extend(self.iter().cloned());
        records
    }
}
