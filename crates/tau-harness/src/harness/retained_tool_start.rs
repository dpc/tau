//! A rejected start has no executor. A capacity wake may retry admission
//! once, never interception or execution. Otherwise settle like a dropped
//! start.
use super::interception::{ConversationHeadSync, PeerPublicationContext, PublicationOutcomeOwners};
use super::*;
use crate::extension::ExtensionState;

/// At most one extra approved payload per harness under global queue pressure.
pub(super) struct RetainedToolStart {
    /// Time limit on waiting for a wake, including previous interception.
    deadline: Instant,
    /// A recovered capacity edge can precede global publication idle.
    ready: bool,
    /// Exact provider declaration, not just the reusable call ID.
    declaration: tau_proto::ToolCallRef,
    /// Frozen destination; None for internal tools.
    provider: Option<tau_proto::ConnectionId>,
    /// Original publication source.
    source: Option<tau_proto::ConnectionId>,
    /// Runtime owner and session generation.
    sync: ConversationHeadSync,
    /// Frozen publication metadata.
    context: PeerPublicationContext,
    /// Exact approved arguments and route.
    start: tau_proto::ToolStarted,
}

impl Harness {
    /// Only ordinary agent invocations have a durable declaration with which
    /// to revalidate delayed dispatch. Never delay private exec handoffs.
    pub(super) fn retain_full_tool_start(
        &mut self,
        source: Option<&tau_proto::ConnectionId>,
        context: &PeerPublicationContext,
        sync: Option<&ConversationHeadSync>,
        start: &tau_proto::ToolStarted,
    ) -> bool {
        let Some(sync) = sync else { return false };
        let Some(receipt) = context.received_at else {
            return false;
        };
        let deadline = receipt + Duration::from_millis(250);
        let rt = &self.tool_routing.tool_runtime;
        if context.retrying_start
            || context.exec.is_some()
            || rt.retained_start.is_some()
            || deadline <= Instant::now()
            || rt.tool_agents.get(&start.call_id) != Some(&sync.cid)
        {
            return false;
        }
        let Some(declaration) = self.wait_tool_call_ref(&sync.cid, &start.call_id) else {
            return false;
        };
        let provider = rt.pending_tool_providers.get(&start.call_id).cloned();
        let mut context = context.clone();
        context.retrying_start = true;
        self.tool_routing.tool_runtime.retained_start = Some(Box::new(RetainedToolStart {
            deadline,
            ready: false,
            declaration,
            provider,
            source: source.cloned(),
            sync: sync.clone(),
            context,
            start: start.clone(),
        }));
        true
    }

    /// Teardown already owns settlement, even if its cancel request parks.
    pub(super) fn discard_retained_start(&mut self, call: &str) {
        self.tool_routing
            .tool_runtime
            .retained_start
            .take_if(|r| r.start.call_id.as_str() == call);
    }

    /// Include the retry cutoff even when the persistence worker never wakes.
    pub(super) fn retained_start_deadline(&self) -> Option<Instant> {
        self.tool_routing
            .tool_runtime
            .retained_start
            .as_ref()
            .map(|r| r.deadline)
    }

    /// A committed cancellation before delivery needs no producer response.
    pub(super) fn cancel_retained_start(&mut self, call: &ToolCallId) {
        let rt = &mut self.tool_routing.tool_runtime;
        if let Some(r) = rt.retained_start.take_if(|r| &r.start.call_id == call)
            && !rt.pending_terminal_observations.contains_key(call)
            && !rt.terminal_report_receipts.contains_key(call)
        {
            self.publish_internal_tool_cancellation(&r.sync.cid, call);
        }
    }

    /// Remember the wake even if an unrelated interception is parked.
    pub(super) fn wake_retained_start(&mut self) {
        if let Some(start) = self.tool_routing.tool_runtime.retained_start.as_mut() {
            start.ready = true;
            self.resolve_retained_start(Instant::now());
        }
    }

    /// Only retry at publication idle. Expiry can still enqueue an ordinary
    /// terminal behind a stall. Take custody before re-entrant publication.
    pub(super) fn resolve_retained_start(&mut self, now: Instant) {
        let idle = self.publish_chain_is_idle();
        let rt = &mut self.tool_routing.tool_runtime;
        let Some(r) = rt
            .retained_start
            .take_if(|r| now >= r.deadline || (r.ready && idle))
        else {
            return;
        };
        let call = &r.start.call_id;
        if rt.tool_agents.get(call) != Some(&r.sync.cid)
            || rt.pending_terminal_observations.contains_key(call)
            || rt.terminal_report_receipts.contains_key(call)
            || self.wait_tool_call_ref(&r.sync.cid, call) != Some(r.declaration)
        {
            return;
        }
        let live = self
            .agent_runtime
            .agent_registry
            .agents
            .get(&r.sync.cid)
            .is_some_and(|agent| {
                !agent.dispatch.terminating
                    && agent.dispatch.pending_cancel.is_none()
                    && agent.identity.session_id == self.session_runtime.current_session_id
                    && agent.identity.agent_id == r.sync.agent_id
            });
        if !live
            || r.sync.session_generation != self.session_runtime.current_session_generation
            || now >= r.deadline
            || self
                .tool_routing
                .tool_runtime
                .pending_tool_providers
                .get(call)
                != r.provider.as_ref()
            || r.provider.as_ref().is_some_and(|id| {
                self.extensions
                    .entries
                    .get(id)
                    .is_none_or(|entry| entry.state == ExtensionState::Disconnected)
            })
        {
            self.reject_invalid_start(&r.context);
            return;
        }
        self.commit_event(
            r.source.as_ref(),
            &r.context,
            Event::ToolStarted(r.start),
            true,
            Some(r.sync),
            PublicationOutcomeOwners {
                ui_interaction: None,
                prompt_acceptance: None,
                start: None,
            },
        );
    }
}
