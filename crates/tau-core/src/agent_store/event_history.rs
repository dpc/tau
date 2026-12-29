//! Repeatable borrowed scans over complete validated histories.

use std::borrow::Cow;

use crate::{Paged, PersistedAgentEvent};

/// A complete journal view; only unprepared disk reads own their records.
pub struct AgentEventHistory<'a>(pub(super) Records<'a>);

/// Managed journals can have a recovered prefix and multiple live pages.
pub(super) enum Records<'a> {
    /// Complete managed history.
    Managed(&'a Paged<PersistedAgentEvent>),
    /// Memory-only slice or unprepared disk read.
    Contiguous(Cow<'a, [PersistedAgentEvent]>),
}

impl AgentEventHistory<'_> {
    /// Returns the record at a durable journal ordinal, if present.
    pub fn get(&self, index: usize) -> Option<&PersistedAgentEvent> {
        match &self.0 {
            Records::Managed(entries) => entries.get(index),
            Records::Contiguous(entries) => entries.get(index),
        }
    }

    /// Returns the creation candidate without materializing the history.
    pub fn first(&self) -> Option<&PersistedAgentEvent> {
        self.get(0)
    }

    /// Visits all records in durable order, borrowing across page boundaries.
    pub fn iter(&self) -> impl DoubleEndedIterator<Item = &PersistedAgentEvent> + Clone {
        let (managed, contiguous) = match &self.0 {
            Records::Managed(entries) => (Some(*entries), &[][..]),
            Records::Contiguous(entries) => (None, entries.as_ref()),
        };
        managed.into_iter().flatten().chain(contiguous)
    }

    /// Materializes a contiguous snapshot only for explicit ownership
    /// transfers.
    pub(super) fn into_owned(self) -> Vec<PersistedAgentEvent> {
        match self.0 {
            Records::Managed(entries) => {
                let mut records = Vec::with_capacity(entries.len());
                records.extend(entries.iter().cloned());
                records
            }
            Records::Contiguous(entries) => entries.into_owned(),
        }
    }
}
