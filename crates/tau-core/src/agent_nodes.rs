//! Borrowed view of materialized transcript entries across branches.

use crate::{AgentNode, Paged};

/// Transcript nodes in stable append order, indexed by node ordinal.
#[derive(Clone, Copy)]
pub struct AgentNodes<'a>(pub(crate) &'a Paged<AgentNode>);

impl<'a> AgentNodes<'a> {
    /// Returns the number of materialized nodes.
    pub fn len(self) -> usize {
        self.0.len()
    }

    /// Reports whether the transcript has any materialized nodes.
    pub fn is_empty(self) -> bool {
        self.0.is_empty()
    }

    /// Returns the most recently materialized node, regardless of branch.
    pub fn last(self) -> Option<&'a AgentNode> {
        self.0.last()
    }

    /// Visits all nodes in append order.
    pub fn iter(self) -> impl DoubleEndedIterator<Item = &'a AgentNode> + Clone {
        self.0.iter()
    }

    /// Visits only the suffix appended by a fold.
    pub(crate) fn iter_from(self, start: usize) -> impl Iterator<Item = &'a AgentNode> {
        self.0.iter_from(start)
    }
}

impl std::ops::Index<usize> for AgentNodes<'_> {
    type Output = AgentNode;
    fn index(&self, index: usize) -> &AgentNode {
        &self.0[index]
    }
}

impl<'a> IntoIterator for AgentNodes<'a> {
    type Item = &'a AgentNode;
    type IntoIter = crate::paged::Iter<'a, AgentNode>;
    fn into_iter(self) -> Self::IntoIter {
        self.0.into_iter()
    }
}
