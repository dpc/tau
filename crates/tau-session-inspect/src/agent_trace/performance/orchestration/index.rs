//! Per-journal ownership of tool terminals, independent of dispatch coverage.

use std::collections::HashMap;

use tau_proto::{
    AgentId, AgentToolTerminalClassified, ObservationId, ToolCallId, ToolCallRef, ToolSourcePhase,
    ToolTerminalCause,
};

use super::{Fact, FactKind, InspectError, projection_error};

/// Selection evidence in increasing order of authority for the reported cause.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Evidence {
    /// Best-effort classification without its canonical append.
    Orphan,
    /// Canonical append without its declaration or cancellation request.
    Partial,
    /// Every required endpoint is local and consistent.
    Resolved,
}

/// Typed lookup shared by tool and wait projection for a single agent.
pub(super) struct Index<'a> {
    /// All selected observations, including unrelated event types.
    pub(super) by_id: HashMap<ObservationId, &'a Fact>,
    /// Display IDs used only for consistency checks.
    calls: HashMap<ToolCallRef, ToolCallId>,
    /// Strongest available cause for each call.
    preferred: HashMap<ToolCallRef, (Evidence, &'a AgentToolTerminalClassified)>,
    /// Only fully resolved classifications can claim a terminal.
    owners: HashMap<ObservationId, ToolCallRef>,
}

impl<'a> Index<'a> {
    /// Validates classifications even for calls without a dispatch observation.
    pub(super) fn new(agent_id: &AgentId, facts: &'a [Fact]) -> Result<Self, InspectError> {
        let mut by_id = HashMap::new();
        for fact in facts {
            if by_id.insert(fact.observation_id, fact).is_some() {
                return Err(projection_error(format!(
                    "agent `{agent_id}` has duplicate observation `{}`",
                    fact.observation_id
                )));
            }
        }
        let mut index = Self {
            by_id,
            calls: declared_calls(facts)?,
            preferred: HashMap::new(),
            owners: HashMap::new(),
        };
        for fact in facts {
            if let FactKind::TerminalClassified(value) = &fact.kind {
                index.classify(agent_id, value)?;
            }
        }
        Ok(index)
    }

    /// Missing declarations degrade; selected observations must declare the
    /// item.
    pub(super) fn declared(
        &self,
        agent: &AgentId,
        call: ToolCallRef,
    ) -> Result<bool, InspectError> {
        let declared = self.calls.contains_key(&call);
        if !declared && self.by_id.contains_key(&call.declaration) {
            return Err(projection_error(format!(
                "agent `{agent}` invalid declaration for call {call:?}"
            )));
        }
        Ok(declared)
    }

    fn classify(
        &mut self,
        agent: &AgentId,
        value: &'a AgentToolTerminalClassified,
    ) -> Result<(), InspectError> {
        let declared = self.declared(agent, value.call)?;
        let canonical = self.validate_terminal(agent, value.call, value.terminal, None)?;
        let request_local = match value.cause {
            ToolTerminalCause::Cancellation { request } => {
                match self.by_id.get(&request).map(|fact| &fact.kind) {
                    None => false,
                    Some(FactKind::Cancellation(q)) if q.target_call == value.call => true,
                    Some(_) => {
                        return Err(projection_error(format!(
                            "agent `{agent}` invalid cancellation request `{request}` for {:?}",
                            value.call
                        )));
                    }
                }
            }
            _ => true,
        };
        let evidence = if !canonical {
            Evidence::Orphan
        } else if !declared || !request_local {
            Evidence::Partial
        } else {
            if self.owners.insert(value.terminal, value.call).is_some()
                || self
                    .preferred
                    .get(&value.call)
                    .is_some_and(|(rank, _)| *rank == Evidence::Resolved)
            {
                return Err(projection_error(format!(
                    "agent `{agent}` conflicting committed classifications for call {:?} or terminal `{}`",
                    value.call, value.terminal
                )));
            }
            Evidence::Resolved
        };
        if self
            .preferred
            .get(&value.call)
            .is_none_or(|(rank, _)| evidence >= *rank)
        {
            self.preferred.insert(value.call, (evidence, value));
        }
        Ok(())
    }

    /// Checks selected endpoints even when other parts of the link are absent.
    fn validate_terminal(
        &self,
        agent: &AgentId,
        call: ToolCallRef,
        id: ObservationId,
        expected_phase: Option<ToolSourcePhase>,
    ) -> Result<bool, InspectError> {
        let Some(fact) = self.by_id.get(&id) else {
            return Ok(false);
        };
        let FactKind::CanonicalTerminal { call_id, phase } = &fact.kind else {
            return Err(projection_error(format!(
                "agent `{agent}` terminal `{id}` is not canonical"
            )));
        };
        if self
            .calls
            .get(&call)
            .is_some_and(|expected| expected != call_id)
            || phase
                .zip(expected_phase)
                .is_some_and(|(actual, expected)| actual != expected)
        {
            return Err(projection_error(format!(
                "agent `{agent}` terminal `{id}` contradicts call {call:?} or phase"
            )));
        }
        Ok(true)
    }

    /// Checks wait and completion references against the authoritative
    /// generation.
    pub(super) fn validate_reference(
        &self,
        agent: &AgentId,
        call: ToolCallRef,
        id: ObservationId,
        phase: Option<ToolSourcePhase>,
    ) -> Result<(), InspectError> {
        let declared = self.declared(agent, call)?;
        self.validate_terminal(agent, call, id, phase)?;
        if declared && self.owners.get(&id).is_some_and(|owner| *owner != call) {
            return Err(projection_error(format!(
                "agent `{agent}` terminal `{id}` belongs to another generation of call {call:?}"
            )));
        }
        Ok(())
    }

    /// Returns the strongest classification even if no endpoint resolves.
    pub(super) fn classification(
        &self,
        call: ToolCallRef,
    ) -> Option<&'a AgentToolTerminalClassified> {
        self.preferred.get(&call).map(|(_, value)| *value)
    }

    /// Only an exact locally classified generation supplies an endpoint.
    pub(super) fn terminal(&self, call: ToolCallRef, id: ObservationId) -> Option<&'a Fact> {
        self.by_id
            .get(&id)
            .copied()
            .filter(|_| self.owners.get(&id) == Some(&call))
    }
}

/// Collects declared calls while retaining no names, arguments, or response
/// body.
fn declared_calls(facts: &[Fact]) -> Result<HashMap<ToolCallRef, ToolCallId>, InspectError> {
    let mut calls = HashMap::new();
    for fact in facts {
        let FactKind::Declaration(declared) = &fact.kind else {
            continue;
        };
        for (call, call_id) in declared {
            if calls.insert(*call, call_id.clone()).is_some() {
                return Err(projection_error(format!(
                    "call {call:?} has multiple declarations"
                )));
            }
        }
    }
    Ok(calls)
}
