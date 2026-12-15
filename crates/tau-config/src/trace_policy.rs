//! Read-time project policy for attributable foreign trace occurrences.

use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::inter_session_policy::ProjectRootGlob;

/// A rule anchored at one endpoint of a logical project pair.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectPairRule {
    /// Apply the rule only if the anchor project matches.
    pub project_root: ProjectRootGlob,
    /// A present allowlist must match the opposite project to grant access.
    pub allow_project_roots: Option<Vec<ProjectRootGlob>>,
    /// Any match against the opposite project vetoes access.
    pub deny_project_roots: Option<Vec<ProjectRootGlob>>,
}

impl ProjectPairRule {
    fn decision(&self, anchor: &Path, opposite: &Path) -> Option<bool> {
        if !self.project_root.matches(anchor) {
            return None;
        }
        let matches =
            |patterns: &Vec<ProjectRootGlob>| patterns.iter().any(|p| p.matches(opposite));
        if self.deny_project_roots.as_ref().is_some_and(matches) {
            return Some(false);
        }
        self.allow_project_roots.as_ref().map(matches)
    }
}

/// Independent reader- and writer-anchored rules for foreign trace access.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct AgentTraceExportPolicy {
    /// Legacy allowlist of writer roots, applicable to every reader.
    pub allow_project_roots: Option<Vec<ProjectRootGlob>>,
    /// Anchor on the reading harness's immutable startup root.
    pub by_reader: Vec<ProjectPairRule>,
    /// Anchor on the writer root stamped on the journal occurrence.
    pub by_writer: Vec<ProjectPairRule>,
}

impl AgentTraceExportPolicy {
    /// Bind the trusted startup root before selecting journal occurrences.
    pub fn for_reader<'a>(&'a self, root: &'a Path) -> TraceReader<'a> {
        TraceReader { policy: self, root }
    }
}

/// Access policy bound to the reading harness, never to tool-supplied input.
#[derive(Clone, Copy)]
pub struct TraceReader<'a> {
    policy: &'a AgentTraceExportPolicy,
    root: &'a Path,
}

impl TraceReader<'_> {
    /// Require an applicable grant and no veto for this occurrence's writer.
    pub fn allows(self, writer: &Path) -> bool {
        let legacy = self
            .policy
            .allow_project_roots
            .as_ref()
            .map(|roots| roots.iter().any(|r| r.matches(writer)));
        permits_pair(
            self.root,
            writer,
            &self.policy.by_reader,
            &self.policy.by_writer,
            legacy,
        )
    }
}

/// Require a positive grant from either end, subject to every applicable veto.
pub(crate) fn permits_pair(
    sender: &Path,
    recipient: &Path,
    outgoing: &[ProjectPairRule],
    incoming: &[ProjectPairRule],
    legacy: Option<bool>,
) -> bool {
    let outgoing = outgoing
        .iter()
        .filter_map(|rule| rule.decision(sender, recipient));
    let incoming = incoming
        .iter()
        .filter_map(|rule| rule.decision(recipient, sender));
    let mut granted = false;
    for decision in legacy.into_iter().chain(outgoing).chain(incoming) {
        if !decision {
            return false;
        }
        granted = true;
    }
    granted
}
