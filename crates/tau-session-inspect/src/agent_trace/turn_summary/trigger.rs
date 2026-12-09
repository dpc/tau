//! Rank attributable activating inputs on the checkpoint's acknowledged branch.
use std::collections::{HashMap, HashSet};
use std::time::Duration;

use tau_core::{AgentTree, PersistedAgentEvent, PersistedAgentEventSeq};
use tau_proto::{AgentHead, AgentMessageKind, Event, NodeId, PromptSubmissionSource};

type Label = (u8, String);
#[derive(Default)]
pub(super) struct Triggers {
    candidates: Vec<(PersistedAgentEventSeq, Label)>,
    nodes: HashMap<NodeId, Label>,
    /// Only selected declarations can attribute wakeups from streamed tool
    /// output.
    streamed: HashSet<tau_proto::ToolCallRef>,
}
impl Triggers {
    pub(super) fn declare_streamed(
        &mut self,
        declaration: tau_proto::ObservationId,
        items: &[u32],
    ) {
        self.streamed
            .extend(items.iter().map(|&item_index| tau_proto::ToolCallRef {
                declaration,
                item_index,
            }));
    }
    pub(super) fn observe(&mut self, r: &PersistedAgentEvent, tree: &AgentTree) {
        if r.event.delivery_delay() == Some(Duration::MAX) {
            return;
        }
        let v = match &r.event {
            Event::AgentPromptSubmitted(v)
                if v.inference_activation
                    && v.internal_kind
                        == Some(tau_proto::InternalPromptKind::BackgroundToolCompletion) =>
            {
                (2, "background completion".into())
            }
            Event::AgentPromptSubmitted(v) if v.inference_activation => {
                source(&v.submission_source)
            }
            Event::AgentPromptSteered(v) if v.inference_activation => source(&v.submission_source),
            Event::AgentUserMessageInjected(v) if v.inference_activation => {
                (1, "harness input".into())
            }
            Event::AgentPassiveContextAppended(v)
                if v.inference_activation
                    && r.trace_origin
                        .as_ref()
                        .is_some_and(|o| o.session_id == v.session_id) =>
            {
                (3, format!("extension output ({})", v.publisher))
            }
            Event::ToolOutputUpdated(v)
                if self.streamed.contains(&v.call) && !tree.tool_output_is_native(v.call) =>
            {
                (2, "tool output".into())
            }
            Event::AgentMessageReceived(v) => match agent_message(v) {
                Some(label) => label,
                None => return,
            },
            event => match publisher(event) {
                Some(name) => (3, format!("{} ({})", event.name(), name.as_str())),
                None => return,
            },
        };
        self.candidates.push((r.seq, v));
    }
    /// Deferred inputs get their node only when the tool round closes.
    pub(super) fn resolve(&mut self, tree: &AgentTree) {
        for (seq, label) in self.candidates.drain(..) {
            if let Some(n) = tree.node_for_durable_event_seq(seq) {
                self.nodes.insert(n, label);
            }
        }
    }
    pub(super) fn exact(&self, head: AgentHead) -> Option<String> {
        let AgentHead::Node(n) = head else {
            return None;
        };
        self.nodes.get(&n).map(|v| v.1.clone())
    }
    pub(super) fn ranked(
        &self,
        tree: &AgentTree,
        through: AgentHead,
        cut: AgentHead,
    ) -> Option<String> {
        let mut cursor = through;
        let mut best: Option<&Label> = None;
        while cursor != cut {
            let AgentHead::Node(n) = cursor else {
                return None;
            };
            if let Some(label) = self.nodes.get(&n)
                && best.is_none_or(|b| b.0 <= label.0)
            {
                best = Some(label);
            }
            cursor = tree
                .node(n)?
                .parent_id
                .map_or(AgentHead::Root, AgentHead::Node);
        }
        best.map(|v| v.1.clone())
    }
}
fn source(s: &PromptSubmissionSource) -> Label {
    match s {
        PromptSubmissionSource::HumanUi => (5, "user".into()),
        PromptSubmissionSource::DelegatedTask => (5, "delegated task".into()),
        PromptSubmissionSource::Extension {
            name,
            timer_fired: true,
        } => (2, format!("timer ({name})")),
        PromptSubmissionSource::Extension { name, .. } => (3, format!("extension {name}")),
        PromptSubmissionSource::HarnessInternal => (1, "harness input".into()),
    }
}

/// Match live message activation, excluding passive initial snapshots. Labels
/// use authenticated sender identity, never watch or message body text.
fn agent_message(v: &tau_proto::AgentMessageReceived) -> Option<Label> {
    let sender = &v.sender_id;
    match v.kind {
        AgentMessageKind::Message if v.cli_origin.is_some() => Some((5, "CLI message".into())),
        AgentMessageKind::Message => Some((4, format!("message from {sender}"))),
        AgentMessageKind::RouteAssignment(_) => {
            Some((4, format!("route assignment from {sender}")))
        }
        AgentMessageKind::WatchProviderStatus
            if v.watch_provider_status.as_ref().is_none_or(|s| s.initial) =>
        {
            None
        }
        AgentMessageKind::WatchWorkStatus
            if v.watch_work_status.as_ref().is_none_or(|s| s.initial) =>
        {
            None
        }
        AgentMessageKind::WatchLongWait if v.watch_long_wait.is_none() => None,
        AgentMessageKind::WatchLifecycle if v.watch_lifecycle.is_none() => None,
        AgentMessageKind::WatchPrompt
        | AgentMessageKind::WatchResponse
        | AgentMessageKind::WatchProviderStatus
        | AgentMessageKind::WatchWorkStatus
        | AgentMessageKind::WatchLongWait
        | AgentMessageKind::WatchLifecycle => Some((2, format!("watch {sender}"))),
    }
}
/// Only incoming message facts can activate; an outgoing send cannot.
fn publisher(event: &Event) -> Option<&tau_proto::MessagePublisherId> {
    match event {
        Event::MessageDelivered(v) => Some(&v.publisher_extension_id),
        Event::MessageEdited(v) => Some(&v.publisher_extension_id),
        Event::MessageDeleted(v) => Some(&v.publisher_extension_id),
        Event::MessageMoved(v) => Some(&v.publisher_extension_id),
        Event::MessageReactionAdded(v) => Some(&v.publisher_extension_id),
        Event::MessageReactionRemoved(v) => Some(&v.publisher_extension_id),
        _ => None,
    }
}
