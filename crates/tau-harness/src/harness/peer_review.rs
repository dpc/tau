//! Local coordinator decisions and their independently committed delivery
//! phases.

use tau_proto::{PeerMessageReviewAction as Action, PeerMessageReviewReference as Reference};

use super::*;

/// A live decision tool, never restored or automatically executed during
/// replay.
#[derive(Clone)]
pub(super) struct PendingReview {
    /// Conversation owning the coordinator tool.
    conversation_id: AgentId,
    /// Tool invocation whose completion is still owed.
    call_id: ToolCallId,
    /// Model-visible tool name.
    tool_name: ToolName,
    /// Declared tool type.
    tool_type: tau_proto::ToolType,
    /// Runtime generation in which the decision was requested.
    generation: SessionGeneration,
    /// Immutable decision, including any separately delivered guidance.
    action: Action,
    /// Exact transition currently awaiting publication.
    expected_update: Option<Action>,
    /// Exact separately published notice for this live attempt.
    notice_message_id: Option<tau_proto::AgentMessageId>,
}

fn outbound_disposition(pending_review: bool) -> &'static str {
    if pending_review {
        "accepted_for_remote_review"
    } else {
        "delivered"
    }
}

impl Harness {
    /// Find the immutable review that owns a still-live release tool.
    pub(super) fn peer_review_for_call(&self, call: &ToolCallId) -> Option<Reference> {
        self.peer_messaging
            .reviews
            .iter()
            .find(|(_, p)| &p.call_id == call)
            .map(|(source, _)| source.clone())
    }
    /// Accepts a local worker's original outbound request into main's journal
    /// without sending a network request or retaining a blocking sender tool.
    #[allow(clippy::too_many_arguments)]
    #[cfg(test)]
    pub(super) fn retain_outbound_review(
        &mut self,
        sender_id: AgentId,
        recipient_session_id: tau_proto::SessionId,
        recipient: tau_proto::ExternalAgentMessageRecipient,
        pin: Option<Box<tau_proto::peer_lane::PeerMessagePin>>,
        message_id: tau_proto::AgentMessageId,
        sender_notice: Option<tau_proto::InterSessionNotice>,
        message: tau_proto::ContextMessage,
        completion: super::subagents_tool::ExternalMessageToolCompletion,
        delivery_delay: Option<Duration>,
        received_at: Instant,
    ) -> Result<(), String> {
        if message.body().trim().is_empty() || message.content_bytes() > 64 * 1024 {
            return Err("peer message must be nonempty and at most 64 KiB".to_owned());
        }
        if self.peer_messaging.pending_external_receive_acks.len()
            >= super::subagents_tool::MAX_INBOUND_PEER_AUTH_JOBS
        {
            return Err("peer receive queue is busy; retry later".to_owned());
        }
        let bytes = message.content_bytes().saturating_add(
            sender_notice
                .as_ref()
                .map_or(0, |notice| notice.notice().content_bytes()),
        );
        let (main, started, rate_admitted_at) = self
            .resolve_peer_entrypoint_recipient(&message_id, bytes)
            .map_err(|_| "local canonical main is unavailable for outbound review".to_owned())?;
        let received = tau_proto::AgentMessageReceived {
            peer_address: None,
            intended_recipient: None,
            route_request: None,
            delivery_delay,
            message_id: message_id.clone(),
            sender_id: sender_id.clone(),
            sender_session_id: None,
            cli_origin: None,
            recipient_id: main,
            kind: tau_proto::AgentMessageKind::Message,
            watch_provider_status: None,
            watch_work_status: None,
            watch_long_wait: None,
            watch_lifecycle: None,
            sender_notice,
            recipient_notice: None,
            message: message.clone(),
            peer_review: Some(tau_proto::PeerMessageReview::Outbound {
                pinned: pin.as_deref().map(|p| Box::new(p.held_target())),
                recipient_session_id,
                recipient,
            }),
        };
        self.peer_messaging.pending_external_receive_acks.insert(
            message_id,
            PendingExternalReceiveAck {
                session_generation: self.session_runtime.current_session_generation,
                recipient: tau_proto::ExternalAgentMessageRecipient::BareEntrypoint,
                expected_receive: received.clone(),
                canceled: false,
                started,
                rate_admitted_at,
                completion: PendingPeerReceiveCompletion::Local {
                    outbound_pin: pin,
                    conversation_id: completion.conversation_id,
                    call_id: completion.call_id,
                    tool_name: completion.tool_name,
                    tool_type: completion.tool_type,
                    sender_id,
                    message,
                    display: Box::new(crate::message_tool_display(&completion.details)),
                },
            },
        );
        self.publish_agent_receive_at(received, received_at);
        Ok(())
    }

    /// Checks the local review gate without granting remote authority or
    /// changing ordinary authentication and admission.
    #[cfg(test)]
    pub(super) fn peer_review_permits(
        &self,
        local: &AgentId,
        session: &tau_proto::SessionId,
        remote: &AgentId,
        outbound: bool,
    ) -> bool {
        self.main_agent_id()
            .and_then(|main| self.session_runtime.agent_store.agent(main.as_str()))
            .is_some_and(|tree| tree.peer_review_permits(local, session, remote, outbound))
    }

    /// Resolves the original local worker without accepting replacement
    /// routing.
    fn reviewed_local_agent(&self, source: &Reference) -> Result<AgentId, String> {
        let entry = self
            .session_runtime
            .agent_store
            .agent(source.main_agent_id.as_str())
            .and_then(|tree| tree.peer_review_entry(source));
        match entry {
            Some(tau_core::AgentEntry::AgentMessage {
                peer_review: Some(tau_proto::PeerMessageReview::Pending { intended_recipient }),
                ..
            }) => Ok(intended_recipient.clone()),
            Some(tau_core::AgentEntry::AgentMessage {
                sender_id,
                peer_review: Some(tau_proto::PeerMessageReview::Outbound { .. }),
                ..
            }) => Ok(sender_id.clone()),
            _ => Err("reference does not identify a retained peer review".to_owned()),
        }
    }

    /// Applies one immutable decision. Successful publication, notice and
    /// delivery each advance through their own committed-event callback.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn decide_peer_review(
        &mut self,
        conversation_id: &AgentId,
        source: Reference,
        action: Action,
        call_id: ToolCallId,
        tool_name: ToolName,
        tool_type: tau_proto::ToolType,
    ) -> Result<(), String> {
        let caller = self
            .ensure_agent_id_for_agent(conversation_id)
            .ok_or_else(|| "review caller is unavailable".to_owned())?;
        if self.main_agent_id() != Some(&caller)
            || source.main_agent_id != caller
            || !self.main_agent_is_eligible(&caller)
        {
            return Err(
                "only this session's available canonical main may decide its reviews".to_owned(),
            );
        }
        if matches!(action, Action::Sent { .. }) {
            return Err("outbound completion is not a coordinator decision".to_owned());
        }
        let local = self.reviewed_local_agent(&source)?;
        let tree = self
            .session_runtime
            .agent_store
            .agent(caller.as_str())
            .expect("retained source");
        let previous = tree.peer_review_decision(&source).cloned();
        if matches!(action, Action::Approve { .. })
            && tree.peer_review_sent(&source).is_none()
            && matches!(
                tree.peer_review_entry(&source),
                Some(tau_core::AgentEntry::AgentMessage {
                    peer_review: Some(tau_proto::PeerMessageReview::Outbound {
                        pinned: None,
                        recipient: tau_proto::ExternalAgentMessageRecipient::BareEntrypoint,
                        ..
                    }),
                    ..
                })
            )
        {
            return Err(
                "retained bare destination has no verified original remote main identity".into(),
            );
        }
        if previous
            .as_ref()
            .is_some_and(|previous| previous != &action)
        {
            return Err(
                "review already has a different immutable decision; retry the original arguments"
                    .to_owned(),
            );
        }
        let notice = match &action {
            Action::Approve { notice, .. } => notice.as_deref(),
            Action::Reject { notice } if !notice.trim().is_empty() => Some(notice.as_str()),
            _ => return Err("rejection requires an explanatory notice".to_owned()),
        };
        if notice.is_some_and(|notice| notice.len() > 64 * 1024) {
            return Err("review notice exceeds 64 KiB".to_owned());
        }
        let already_delivered = self
            .session_runtime
            .agent_store
            .worker_peer_review_receipt(&local, &source)
            .ok_or_else(|| {
                "reviewed worker history is unavailable; load the original worker before retrying"
                    .to_owned()
            })?;
        if matches!(action, Action::Reject { .. })
            && (already_delivered || tree.peer_review_sent(&source).is_some())
        {
            return Err("a delivered or remotely accepted message cannot be rejected".to_owned());
        }
        if self.review_continuation_is_live(&source) {
            return Err("review decision is pending; retry later".to_owned());
        }
        let stale = self
            .peer_messaging
            .reviews
            .keys()
            .filter(|source| !self.review_continuation_is_live(source))
            .cloned()
            .collect::<Vec<_>>();
        for source in stale {
            self.peer_messaging.reviews.remove(&source);
        }
        if self.peer_messaging.reviews.len() >= super::subagents_tool::MAX_INBOUND_PEER_AUTH_JOBS {
            return Err("review decision queue is busy; retry later".to_owned());
        }
        self.peer_messaging.reviews.insert(
            source.clone(),
            PendingReview {
                conversation_id: conversation_id.clone(),
                call_id,
                tool_name,
                tool_type,
                generation: self.session_runtime.current_session_generation,
                expected_update: previous.is_none().then(|| action.clone()),
                notice_message_id: None,
                action: action.clone(),
            },
        );
        if previous.is_some() {
            self.advance_peer_review(&source);
        } else {
            self.publish_event(
                Some(harness_connection_id()),
                Event::PeerMessageReviewUpdated(tau_proto::PeerMessageReviewUpdated {
                    source,
                    action,
                }),
            );
        }
        Ok(())
    }

    /// Verifies that only a current canonical-main tool can drive a live phase.
    pub(super) fn review_continuation_is_live(&self, source: &Reference) -> bool {
        self.peer_messaging
            .reviews
            .get(source)
            .is_some_and(|pending| {
                pending.generation == self.session_runtime.current_session_generation
                    && self.main_agent_id() == Some(&source.main_agent_id)
                    && self.main_agent_is_eligible(&source.main_agent_id)
                    && self
                        .tool_routing
                        .tool_runtime
                        .tool_agents
                        .get(&pending.call_id)
                        == Some(&pending.conversation_id)
                    && self
                        .agent_runtime
                        .agent_registry
                        .agents
                        .get(&pending.conversation_id)
                        .and_then(|agent| agent.identity.agent_id.as_ref())
                        == Some(&source.main_agent_id)
            })
    }

    /// Distinguishes retries of the same retained decision during delayed
    /// publication, including failure cleanup after the old tool was canceled.
    pub(super) fn review_tool_matches(&self, source: &Reference, call_id: &ToolCallId) -> bool {
        self.peer_messaging
            .reviews
            .get(source)
            .is_some_and(|pending| &pending.call_id == call_id)
    }

    /// Notice occurrence identity also protects against reuse of a provider's
    /// tool-call ID by a later attempt for the same retained source.
    pub(super) fn review_notice_matches(
        &self,
        source: &Reference,
        message_id: &tau_proto::AgentMessageId,
    ) -> bool {
        self.peer_messaging
            .reviews
            .get(source)
            .is_some_and(|pending| pending.notice_message_id.as_ref() == Some(message_id))
    }

    /// Identical semantic updates may satisfy an identical explicit retry; an
    /// old different update must never fail or advance the current
    /// continuation.
    pub(super) fn review_update_matches(
        &self,
        update: &tau_proto::PeerMessageReviewUpdated,
    ) -> bool {
        self.peer_messaging
            .reviews
            .get(&update.source)
            .is_some_and(|pending| pending.expected_update.as_ref() == Some(&update.action))
    }

    /// Rejects stale publication rather than allowing a canceled tool to
    /// decide.
    pub(super) fn validate_peer_review_update(&mut self, event: &Event) -> bool {
        let Event::PeerMessageReviewUpdated(update) = event else {
            return true;
        };
        if !self.review_update_matches(update) {
            return false;
        }
        let valid = self.review_continuation_is_live(&update.source);
        if !valid {
            self.fail_peer_review(&update.source, "review authority changed before commit");
        }
        valid
    }

    /// Advances only live decisions, never authorization restored from a
    /// journal.
    pub(super) fn complete_peer_review_update(&mut self, event: &Event) {
        let Event::PeerMessageReviewUpdated(update) = event else {
            return;
        };
        let Some(pending) = self.peer_messaging.reviews.get_mut(&update.source) else {
            return;
        };
        pending.expected_update = None;
        if let Action::Sent { pending_review, .. } = &update.action {
            self.finish_peer_review(&update.source, outbound_disposition(*pending_review), true);
        } else {
            self.advance_peer_review(&update.source);
        }
    }

    /// Completes one tool without claiming remote execution or inference.
    pub(super) fn finish_peer_review(
        &mut self,
        source: &Reference,
        status: &str,
        new_message: bool,
    ) {
        let Some(pending) = self.peer_messaging.reviews.remove(source) else {
            return;
        };
        if self.has_deferred_tool_cancellation(&pending.conversation_id, &pending.call_id) {
            return;
        }
        let allow = match &pending.action {
            Action::Approve { allow, .. } => match allow {
                tau_proto::PeerMessageReviewAllow::Message => "message",
                tau_proto::PeerMessageReviewAllow::Direction => "direction",
                tau_proto::PeerMessageReviewAllow::Conversation => "conversation",
            },
            _ => "none",
        };
        let mut fields = vec![
            ("status".into(), status.into()),
            ("allow".into(), allow.into()),
            (
                "new_message".into(),
                tau_proto::CborValue::Bool(new_message),
            ),
        ];
        fields.push((
            "allowance".into(),
            self.review_allowance_status(source, &pending.action).into(),
        ));
        let main = self
            .session_runtime
            .agent_store
            .agent(source.main_agent_id.as_str());
        if !new_message {
            fields.push(("receipt".into(), "retained".into()));
            if let Some(pending_review) =
                main.and_then(|tree| tree.peer_review_sent_pending_review(source))
            {
                fields.push((
                    "recorded_disposition".into(),
                    outbound_disposition(pending_review).into(),
                ));
            }
        }
        if let Some(tau_core::AgentEntry::AgentMessage { message_id, .. }) =
            main.and_then(|tree| tree.peer_review_entry(source))
        {
            fields.push(("msg_id".into(), message_id.to_string().into()));
        }
        let result = tau_proto::CborValue::Map(fields);
        let mut display = crate::peer_review_release_display(source);
        let result = if new_message
            && status == "delivered"
            && matches!(
                pending.action,
                Action::Approve {
                    allow: tau_proto::PeerMessageReviewAllow::Message,
                    notice: None
                }
            ) {
            display.info_chips.push("committed".to_owned());
            if let Some(tau_core::AgentEntry::AgentMessage { message_id, .. }) = self
                .session_runtime
                .agent_store
                .agent(source.main_agent_id.as_str())
                .and_then(|tree| tree.peer_review_entry(source))
            {
                crate::message_committed_receipt(message_id)
            } else {
                result
            }
        } else {
            result
        };
        self.finish_harness_owned_tool_with_cbor_result(
            &pending.conversation_id,
            pending.call_id,
            pending.tool_name,
            pending.tool_type,
            result,
            Some(display),
        );
    }

    /// Drops only the live continuation; a committed decision or notice
    /// survives and an explicit identical retry can resume the remaining
    /// phases.
    pub(super) fn fail_peer_review(&mut self, source: &Reference, error: &str) {
        let Some(pending) = self.peer_messaging.reviews.remove(source) else {
            return;
        };
        if self.has_deferred_tool_cancellation(&pending.conversation_id, &pending.call_id) {
            return;
        }
        let details = tau_proto::ToolOutput::new()
            .body(error)
            .custom_header(
                "allowance",
                self.review_allowance_status(source, &pending.action),
            )
            .into_cbor()
            .expect("valid peer review diagnostic");
        self.finish_harness_owned_tool_with_display_error(
            &pending.conversation_id,
            pending.call_id,
            pending.tool_name,
            pending.tool_type,
            "review-decision-incomplete".to_owned(),
            Some(details),
            Some(tau_proto::ToolUseState {
                status: tau_proto::ToolUseStatus::Error,
                status_text: error.to_owned(),
                ..crate::peer_review_release_display(source)
            }),
        );
    }

    /// Reports historical scope without implying a current routing grant.
    fn review_allowance_status(&self, source: &Reference, action: &Action) -> &'static str {
        let Some(main) = self
            .session_runtime
            .agent_store
            .agent(source.main_agent_id.as_str())
        else {
            return "not_committed";
        };
        if main.peer_review_decision(source).is_none() {
            return "not_committed";
        }
        match action {
            Action::Approve {
                allow: tau_proto::PeerMessageReviewAllow::Message,
                ..
            } => "message",
            Action::Approve { .. } => {
                if matches!(
                    main.peer_review_entry(source),
                    Some(tau_core::AgentEntry::AgentMessage {
                        peer_review: Some(tau_proto::PeerMessageReview::Outbound {
                            recipient: tau_proto::ExternalAgentMessageRecipient::BareEntrypoint,
                            ..
                        }),
                        ..
                    })
                ) && main.peer_review_sent(source).is_none()
                {
                    "pending_resolution"
                } else {
                    "historical_only"
                }
            }
            _ => "rejected",
        }
    }

    /// First commits local guidance, then rejects or releases the original.
    pub(super) fn advance_peer_review(&mut self, source: &Reference) {
        let result = self.advance_peer_review_inner(source);
        if let Err(error) = result {
            self.fail_peer_review(source, &error);
        }
    }

    fn advance_peer_review_inner(&mut self, source: &Reference) -> Result<(), String> {
        if !self.review_continuation_is_live(source) {
            return Err("review tool or canonical main is unavailable".to_owned());
        }
        let pending = self
            .peer_messaging
            .reviews
            .get(source)
            .expect("live review")
            .clone();
        let local = self.reviewed_local_agent(source)?;
        let notice_delivered = self
            .session_runtime
            .agent_store
            .worker_peer_review_notice(&local, source)
            .ok_or_else(|| "original worker history must be loaded before retrying".to_owned())?;
        let notice = match &pending.action {
            Action::Approve { notice, .. } => notice.as_deref(),
            Action::Reject { notice } => Some(notice.as_str()),
            Action::Sent { .. } => unreachable!(),
        };
        if let Some(notice) = notice
            && !notice_delivered
        {
            return self.publish_review_notice(source, &local, notice);
        }
        if matches!(pending.action, Action::Reject { .. }) {
            self.finish_peer_review(source, "rejected", false);
            return Ok(());
        }
        let main = self
            .session_runtime
            .agent_store
            .agent(source.main_agent_id.as_str())
            .expect("source");
        if main.peer_review_sent(source).is_some() {
            self.finish_peer_review(source, "already_accepted", false);
        } else if main.peer_review_source(source).is_some() {
            let already = self.release_peer_review(
                &pending.conversation_id,
                source.clone(),
                pending.call_id,
                pending.tool_name,
                pending.tool_type,
            )?;
            if already {
                self.finish_peer_review(source, "already_delivered", false);
            }
        } else {
            self.send_reviewed_outbound(source, &local, pending)?;
        }
        Ok(())
    }

    /// Separate ordinary local-agent message: its body is never inserted into
    /// the peer's immutable envelope or attributed to the remote sender.
    fn publish_review_notice(
        &mut self,
        source: &Reference,
        local: &AgentId,
        notice: &str,
    ) -> Result<(), String> {
        if self.agent_message_recipient_status(local.as_str()) != AgentMessageRecipientStatus::Live
        {
            return Err("local worker is unavailable for the review notice".to_owned());
        }
        let allow = match self
            .peer_messaging
            .reviews
            .get(source)
            .map(|pending| &pending.action)
        {
            Some(Action::Approve { allow, .. }) => Some(*allow),
            _ => None,
        };
        let received = tau_proto::AgentMessageReceived {
            peer_address: None,
            intended_recipient: None,
            route_request: None,
            delivery_delay: None,
            message_id: super::subagents_tool::next_agent_message_id(&source.main_agent_id),
            sender_id: source.main_agent_id.clone(),
            sender_session_id: None,
            cli_origin: None,
            recipient_id: local.clone(),
            kind: tau_proto::AgentMessageKind::Message,
            watch_provider_status: None,
            watch_work_status: None,
            watch_long_wait: None,
            watch_lifecycle: None,
            sender_notice: None,
            recipient_notice: None,
            peer_review: Some(tau_proto::PeerMessageReview::Notice {
                source: source.clone(),
                allow,
            }),
            message: notice.into(),
        };
        if self.peer_messaging.pending_external_receive_acks.len()
            >= super::subagents_tool::MAX_INBOUND_PEER_AUTH_JOBS
        {
            return Err("peer receive queue is busy; retry the decision".to_owned());
        }
        let rate_admitted_at = self.admit_peer_input(
            local,
            super::subagents_tool::external_agent_message_admission_bytes(&received),
        )?;
        self.peer_messaging
            .reviews
            .get_mut(source)
            .expect("live review")
            .notice_message_id = Some(received.message_id.clone());
        self.peer_messaging.pending_external_receive_acks.insert(
            received.message_id.clone(),
            PendingExternalReceiveAck {
                session_generation: self.session_runtime.current_session_generation,
                recipient: tau_proto::ExternalAgentMessageRecipient::Exact(local.clone()),
                expected_receive: received.clone(),
                canceled: false,
                started: false,
                rate_admitted_at,
                completion: PendingPeerReceiveCompletion::ReviewNotice {
                    source: source.clone(),
                    call_id: self.peer_messaging.reviews[source].call_id.clone(),
                },
            },
        );
        self.publish_event(
            Some(harness_connection_id()),
            Event::AgentMessageReceived(received),
        );
        Ok(())
    }

    fn send_reviewed_outbound(
        &mut self,
        source: &Reference,
        local: &AgentId,
        pending: PendingReview,
    ) -> Result<(), String> {
        let entry = self
            .session_runtime
            .agent_store
            .agent(source.main_agent_id.as_str())
            .and_then(|tree| tree.peer_review_entry(source))
            .cloned();
        let Some(tau_core::AgentEntry::AgentMessage {
            delivery_delay,
            message_id,
            message,
            sender_notice,
            peer_review:
                Some(tau_proto::PeerMessageReview::Outbound {
                    recipient_session_id,
                    recipient,
                    pinned,
                }),
            ..
        }) = entry
        else {
            return Err("retained outbound review is unavailable".to_owned());
        };
        if self.agent_message_recipient_status(local.as_str()) != AgentMessageRecipientStatus::Live
        {
            return Err("original sending worker is unavailable".to_owned());
        }
        let conversation = self
            .agent_runtime
            .agent_registry
            .agents
            .iter()
            .find(|(_, agent)| agent.identity.agent_id.as_ref() == Some(local))
            .map(|(id, _)| id.clone())
            .ok_or_else(|| "original sending worker is unavailable".to_owned())?;
        self.dispatch_reviewed_external_message(
            &conversation,
            recipient_session_id,
            recipient,
            message,
            Some(super::subagents_tool::ExternalMessageToolCompletion {
                conversation_id: pending.conversation_id,
                session_generation: pending.generation,
                call_id: pending.call_id,
                tool_name: pending.tool_name,
                tool_type: pending.tool_type,
                details: tau_proto::CborValue::Null,
            }),
            message_id,
            sender_notice,
            delivery_delay,
            pinned,
        )
    }

    /// Consumes only the authenticated transport result of a live release tool.
    pub(super) fn complete_reviewed_outbound(
        &mut self,
        command: &crate::event::ExternalMessageToolCompletedCommand,
        current_attempt: bool,
    ) -> bool {
        let source = self
            .peer_messaging
            .reviews
            .iter()
            .find(|(_, pending)| pending.call_id == command.call_id)
            .map(|(source, _)| source.clone());
        let Some(source) = source else { return false };
        if !current_attempt || !self.reviewed_outbound_completion_matches(&source, command) {
            return true;
        }
        self.peer_messaging
            .pending_external_message_auth
            .remove(&command.auth_message_id);
        if !self.review_continuation_is_live(&source) {
            self.fail_peer_review(&source, "review authority changed during remote delivery");
            return true;
        }
        use tau_proto::ExternalAgentMessageFailure as Failure;

        use crate::event::ExternalMessageDeliveryError;
        match &command.result {
            Ok(accepted) => {
                let recipient_id = accepted
                    .review_recipient
                    .as_ref()
                    .unwrap_or(&accepted.recipient_id)
                    .clone();
                self.publish_event(
                    Some(harness_connection_id()),
                    Event::AgentMessageSent(tau_proto::AgentMessageSent {
                        peer_address: None,
                        review_recipient: accepted.review_recipient.clone(),
                        message_id: command.auth_message_id.clone(),
                        sender_id: command.sender_id.clone(),
                        recipient: tau_proto::AgentMessageRecipient::ExternalAgent {
                            session_id: command.recipient_session_id.clone(),
                            agent_id: accepted.recipient_id.clone(),
                        },
                        kind: command.kind,
                        sender_notice: command.sender_notice.clone(),
                        message: command.message.clone(),
                    }),
                );
                let action = Action::Sent {
                    recipient_id,
                    pending_review: accepted.review_recipient.is_some(),
                };
                self.peer_messaging
                    .reviews
                    .get_mut(&source)
                    .expect("live review")
                    .expected_update = Some(action.clone());
                self.publish_event(
                    Some(harness_connection_id()),
                    Event::PeerMessageReviewUpdated(tau_proto::PeerMessageReviewUpdated {
                        source,
                        action,
                    }),
                );
            }
            Err(ExternalMessageDeliveryError::Target(failure)) => {
                let reason = match failure {
                    Failure::TargetSessionChanged => "session changed",
                    Failure::NoInterSessionReceiver => "no session main",
                    Failure::RecipientStopped => "recipient stopped",
                    Failure::RecipientRestoredUnavailable => "delegation unavailable",
                    Failure::RecipientUnknown => "unknown recipient",
                    Failure::Rejected => "message rejected",
                };
                self.fail_peer_review(&source, &format!("attempt rejected: {reason}"));
            }
            Err(ExternalMessageDeliveryError::Local(_)) => {
                self.fail_peer_review(&source, "delivery uncertain; retry may duplicate")
            }
        }
        true
    }

    /// A tool ID alone is not an attempt or message identity. Match the
    /// immutable retained request before accepting a callback result or
    /// binding an alias.
    fn reviewed_outbound_completion_matches(
        &self,
        source: &Reference,
        command: &crate::event::ExternalMessageToolCompletedCommand,
    ) -> bool {
        let Some(pending) = self.peer_messaging.reviews.get(source) else {
            return false;
        };
        if pending.conversation_id != command.conversation_id
            || pending.generation != command.session_generation
            || command.kind != tau_proto::AgentMessageKind::Message
            || !command.publish_sent
        {
            return false;
        }
        let Some(tau_core::AgentEntry::AgentMessage {
            delivery_delay,
            message_id,
            sender_id,
            sender_notice,
            message,
            peer_review:
                Some(tau_proto::PeerMessageReview::Outbound {
                    recipient_session_id,
                    recipient,
                    ..
                }),
            ..
        }) = self
            .session_runtime
            .agent_store
            .agent(source.main_agent_id.as_str())
            .and_then(|tree| tree.peer_review_entry(source))
        else {
            return false;
        };
        let recipient_matches = match (&command.result, recipient) {
            (Ok(accepted), tau_proto::ExternalAgentMessageRecipient::Exact(expected)) => {
                accepted
                    .review_recipient
                    .as_ref()
                    .unwrap_or(&accepted.recipient_id)
                    == expected
            }
            _ => true,
        };
        message_id == &command.auth_message_id
            && delivery_delay == &command.delivery_delay
            && sender_id == &command.sender_id
            && sender_notice == &command.sender_notice
            && message == &command.message
            && recipient_session_id == &command.recipient_session_id
            && recipient_matches
    }
}
