//! Exact-session local CLI ingress and ephemeral one-shot response
//! capabilities.
//!
//! This is same-user UI IPC, not cooperative inter-harness callback transport.
//! Ordinary receive publication owns durability; the socket owns only the
//! reply.

use tau_proto::CliMessageResult;

use super::*;
use crate::agent::PendingPromptSource;
use crate::response_schema::{MAX_CORRECTIONS, ResponseValidator};

const CALLER_DISCONNECTED: &str = "CLI caller disconnected; response was not delivered";

/// Socket-owned single response, buffered if submission races delivery ACK.
pub(super) struct CliReplyEndpoint {
    /// Live local socket owning this endpoint.
    pub(super) connection: tau_proto::ConnectionId,
    /// Whether the durable delivery acknowledgement has been enqueued.
    acknowledged: bool,
    /// An already-consumed response waiting behind its delivery
    /// acknowledgement.
    response: Option<CliMessageResult>,
    /// Schema compiled before recipient admission, for this socket only.
    validator: Option<ResponseValidator>,
    /// Exact agent and outer turn that consumed this request at dispatch.
    consumed_by: Option<(
        AgentId,
        tau_proto::AgentOuterTurnId,
        tau_core::PersistedAgentEventSeq,
    )>,
    /// Challenging a final spends this address's reminder, not its reply or
    /// handoff.
    reminded: bool,
    /// An explicit handoff is one-shot even if the worker later becomes main.
    forwarded: bool,
    /// Invalid submissions so far.
    failures: u8,
}

enum ReplySubmission {
    Rejected(String),
    Correction { correction: u8, error: String },
    Terminal(CliMessageResult),
}

impl CliReplyEndpoint {
    /// Validate the reply and record any correction attempt before routing it.
    fn submit(&mut self, message: String) -> ReplySubmission {
        if self.response.is_some() {
            return ReplySubmission::Rejected("CLI response address already used".to_owned());
        }
        let validation = if message.len() > 64 * 1024 {
            Err("CLI response exceeds the 64 KiB limit".to_owned())
        } else if let Some(validator) = &self.validator {
            validator.validate(&message)
        } else if message.trim().is_empty() {
            return ReplySubmission::Rejected("text or attachments required".into());
        } else {
            Ok(())
        };
        if let Err(reason) = validation {
            if self.validator.is_none() {
                return ReplySubmission::Rejected(reason);
            }
            self.failures += 1;
            if self.failures <= MAX_CORRECTIONS {
                return ReplySubmission::Correction {
                    correction: self.failures,
                    error: format!(
                        "CLI response correction {}/{MAX_CORRECTIONS}: {reason}. Send corrected JSON to the same address using prior work. Do not repeat the task.",
                        self.failures
                    ),
                };
            }
            return ReplySubmission::Terminal(CliMessageResult::ResponseFailed {
                reason: format!(
                    "CLI response failed schema validation after {} attempts: {reason}",
                    self.failures
                ),
            });
        }
        ReplySubmission::Terminal(CliMessageResult::Response { message })
    }
}

impl super::peer_messaging::PeerMessagingState {
    /// Only the dispatch that consumes the request can owe a reminder.
    pub(super) fn arm_cli_reply_reminders(
        &mut self,
        cid: &AgentId,
        agent: &Agent,
        prompt: &AgentPromptId,
        tree: &tau_core::AgentTree,
        branch: &HashSet<tau_core::NodeId>,
    ) {
        if self.cli_replies.is_empty() {
            return;
        }
        // A first checkpoint precedes ensure_outer_turn_started.
        let turn = agent
            .turn
            .outer_turn
            .active_id()
            .cloned()
            .unwrap_or_else(|| tau_proto::AgentOuterTurnId::for_prompt(prompt));
        for wake in &agent.dispatch.pending_message_wakes {
            if let Some(node) = wake.node_id.filter(|node| branch.contains(node))
                && let Some(tau_core::AgentEntry::AgentMessage {
                    cli_origin: Some(tau_proto::CliMessageOrigin::FinalResponse { recipient }),
                    ..
                }) = tree.node(node).map(|node| &node.entry)
                && let Some(endpoint) = self.cli_replies.get_mut(recipient)
            {
                endpoint.consumed_by =
                    Some((cid.clone(), turn.clone(), wake.source.durable_event_seq()));
            }
        }
    }
}

impl Harness {
    /// Admit one CLI message without constructing a sender agent or session.
    pub(super) fn handle_cli_message(
        &mut self,
        client_id: &tau_proto::ConnectionId,
        request: tau_proto::CliMessageRequest,
        received_at: Instant,
    ) {
        if let Err(reason) = self.queue_cli_message(client_id, request, received_at) {
            // Admission did not create an endpoint. A duplicate request may
            // share this connection with the endpoint of an earlier request.
            let _ = enqueue_cli_result(
                &mut self.runtime_io.bus,
                client_id,
                CliMessageResult::Rejected { reason },
            );
        }
    }

    /// Reject an uncommitted CLI request and retire its response capability.
    pub(super) fn fail_cli_message(&mut self, client_id: &tau_proto::ConnectionId, reason: String) {
        self.peer_messaging
            .cli_replies
            .retain(|_, endpoint| &endpoint.connection != client_id);
        let _ = enqueue_cli_result(
            &mut self.runtime_io.bus,
            client_id,
            CliMessageResult::Rejected { reason },
        );
    }

    fn queue_cli_message(
        &mut self,
        client_id: &tau_proto::ConnectionId,
        request: tau_proto::CliMessageRequest,
        received_at: Instant,
    ) -> Result<(), String> {
        let admission = self.ui_runtime.exact_session_admissions.get(client_id);
        if !self.is_attached_socket_ui(client_id)
            || !admission.is_some_and(|admission| {
                admission.session_id == request.session_id
                    && admission.generation == self.session_runtime.current_session_generation
            })
            || request.session_id != self.session_runtime.current_session_id
        {
            return Err("CLI message requires exact-session UI admission".to_owned());
        }
        if self.peer_messaging.cli_connections.contains_key(client_id) {
            return Err("only one CLI message is allowed per connection".to_owned());
        }
        let mut message = request.message;
        let validator = if let Some(source) = request.response_schema {
            if !request.wait_response {
                return Err("response schema requires wait_response".to_owned());
            }
            let (schema, validator) = ResponseValidator::compile(&source)
                .map_err(|reason| format!("invalid response schema: {reason}"))?;
            message.push_str(&format!("\n\nSend your final reply with the message tool. Its message text must be exactly one JSON value with unique object keys, without Markdown or explanation. JSON Schema: {schema}"));
            Some(validator)
        } else {
            None
        };
        if message.len() > 64 * 1024 {
            return Err("CLI message exceeds the 64 KiB limit".to_owned());
        }
        if self.peer_messaging.pending_external_receive_acks.len() >= 16 {
            return Err("message receive commit queue is busy".to_owned());
        }
        self.validate_agent_message_delivery_delay(request.delivery_delay, received_at)?;
        // The label is explicitly a CLI origin, not an agent identity. The
        // separate opaque reply address cannot collide with valid agent ids.
        use rand::Rng as _;
        let nonce: String = (&mut self.agent_runtime.agent_registry.id_rng)
            .sample_iter(rand::distributions::Alphanumeric)
            .take(32)
            .map(char::from)
            .collect();
        let sender_id = crate::parse_agent_id(format!("cli-{nonce}"));
        let message_id = tau_proto::AgentMessageId::parse(format!("cli-{nonce}"))
            .expect("generated CLI message id");
        let (recipient_id, started, rate_admitted_at) = match &request.recipient {
            tau_proto::ExternalAgentMessageRecipient::Exact(agent_id) => {
                if self.agent_message_recipient_status(agent_id.as_str())
                    != AgentMessageRecipientStatus::Live
                {
                    return Err("recipient is unavailable, stopped, or unknown".to_owned());
                }
                (
                    agent_id.clone(),
                    false,
                    self.admit_peer_input(agent_id, message.len())?,
                )
            }
            tau_proto::ExternalAgentMessageRecipient::BareEntrypoint => self
                .resolve_peer_entrypoint_recipient(&message_id, message.len())
                .map_err(|error| error.into_diagnostic())?,
        };
        let cli_origin = if request.wait_response {
            let recipient = format!("!cli-{nonce}");
            self.peer_messaging.cli_replies.insert(
                recipient.clone(),
                CliReplyEndpoint {
                    connection: client_id.clone(),
                    acknowledged: false,
                    response: None,
                    validator,
                    consumed_by: None,
                    reminded: false,
                    forwarded: false,
                    failures: 0,
                },
            );
            tau_proto::CliMessageOrigin::FinalResponse { recipient }
        } else {
            tau_proto::CliMessageOrigin::OneWay
        };
        self.peer_messaging.cli_connections.insert(
            client_id.clone(),
            self.session_runtime.current_session_generation,
        );
        let received = tau_proto::AgentMessageReceived {
            delivery_delay: request.delivery_delay,
            peer_address: None,
            intended_recipient: None,
            route_request: None,
            peer_review: None,
            message_id: message_id.clone(),
            sender_id,
            sender_session_id: None,
            cli_origin: Some(cli_origin),
            recipient_id,
            kind: tau_proto::AgentMessageKind::Message,
            watch_provider_status: None,
            watch_work_status: None,
            watch_long_wait: None,
            watch_lifecycle: None,
            sender_notice: None,
            recipient_notice: None,
            message: message.into(),
        };
        self.peer_messaging.pending_external_receive_acks.insert(
            message_id,
            PendingExternalReceiveAck {
                session_generation: self.session_runtime.current_session_generation,
                recipient: request.recipient,
                expected_receive: received.clone(),
                canceled: false,
                started,
                rate_admitted_at,
                completion: PendingPeerReceiveCompletion::Cli {
                    client_id: client_id.clone(),
                },
            },
        );
        self.publish_agent_receive_at(received, received_at);
        Ok(())
    }

    /// Only main's original consuming turn can forward a live request.
    pub(super) fn cli_forward_source(&self, cid: &AgentId, address: &str) -> Option<u64> {
        let endpoint = self.peer_messaging.cli_replies.get(address)?;
        if endpoint.forwarded {
            return None;
        }
        self.pending_cli_occurrence(cid, endpoint)
    }

    /// Resolve only the exact occurrence exposed to this still-live turn.
    fn pending_cli_occurrence(&self, cid: &AgentId, endpoint: &CliReplyEndpoint) -> Option<u64> {
        let (owner, turn, seq) = endpoint.consumed_by.as_ref()?;
        (endpoint.response.is_none()
            && owner == cid
            && self
                .agent_runtime
                .agent_registry
                .agents
                .get(cid)?
                .turn
                .outer_turn
                .active_id()
                == Some(turn)
            && self
                .peer_messaging
                .cli_connections
                .get(&endpoint.connection)
                == Some(&self.session_runtime.current_session_generation))
        .then_some(seq.get())
    }

    /// Worker admission transfers the obligation. Its own dispatch arms it.
    pub(super) fn transfer_cli_reply(&mut self, address: &str, main: &AgentId) {
        if let Some(endpoint) = self.peer_messaging.cli_replies.get_mut(address) {
            endpoint.forwarded = true;
            endpoint.consumed_by.take_if(|(owner, _, _)| owner == main);
        }
    }

    fn owes_cli_reminder(&self, cid: &AgentId, endpoint: &CliReplyEndpoint) -> bool {
        !endpoint.reminded && self.pending_cli_occurrence(cid, endpoint).is_some()
    }

    /// Capture only requests exposed to this turn, including earlier tool
    /// rounds.
    pub(super) fn pending_cli_replies(&self, cid: &AgentId) -> Vec<String> {
        let mut addresses: Vec<_> = self
            .peer_messaging
            .cli_replies
            .iter()
            .filter(|(_, endpoint)| self.owes_cli_reminder(cid, endpoint))
            .map(|(address, _)| address.clone())
            .collect();
        addresses.sort_unstable();
        addresses
    }

    /// Prepare guidance without spending the reminder until its steer commits.
    /// A challenged response still needs a successor if the socket closes
    /// during interception.
    pub(super) fn cli_reply_reminder(
        &self,
        cid: &AgentId,
        owner: tau_proto::AgentHead,
        mut addresses: Vec<String>,
        status: bool,
    ) -> Option<PendingPrompt> {
        addresses.retain(|address| {
            self.peer_messaging
                .cli_replies
                .get(address)
                .is_some_and(|e| self.owes_cli_reminder(cid, e))
        });
        let text = if addresses.is_empty() {
            if status {
                return None;
            }
            "The CLI reply is no longer pending. Finish normally.".to_owned()
        } else {
            format!(
                "A final answer here does not reach waiting CLI callers. Use the message tool to reply separately to each pending recipient_id: {}. Follow each original request's response format and reuse your work.",
                addresses.join(", ")
            )
        };
        let mut prompt = PendingPrompt::semantic(text, tau_proto::SemanticEnvelope::SessionNotice);
        prompt.source = PendingPromptSource::FinalChallenge {
            owner,
            replies: Some(addresses),
        };
        Some(prompt)
    }

    /// A committed CLI steer consumes each still-live reminder once.
    pub(super) fn commit_cli_reminder(&mut self, addresses: &[String]) {
        for address in addresses {
            if let Some(endpoint) = self.peer_messaging.cli_replies.get_mut(address) {
                endpoint.reminded = true;
            }
        }
    }

    /// Consume a local CLI reply address once, without a fictitious sent fact.
    pub(crate) fn publish_cli_response(
        &mut self,
        recipient: &str,
        message: String,
    ) -> Result<(), String> {
        let endpoint = self
            .peer_messaging
            .cli_replies
            .get_mut(recipient)
            .ok_or_else(|| {
                "CLI response address expired, already used, or belongs to another harness"
                    .to_owned()
            })?;
        let client_id = endpoint.connection.clone();
        if self.peer_messaging.cli_connections.get(&client_id)
            != Some(&self.session_runtime.current_session_generation)
        {
            return Err("CLI response address expired".to_owned());
        }
        let response = match endpoint.submit(message) {
            ReplySubmission::Rejected(reason) => return Err(reason),
            ReplySubmission::Correction { correction, error } => {
                if endpoint.acknowledged
                    && !send_correction(&mut self.runtime_io.bus, &client_id, correction)
                {
                    self.peer_messaging.cli_replies.remove(recipient);
                    return Err(CALLER_DISCONNECTED.to_owned());
                }
                return Err(error);
            }
            ReplySubmission::Terminal(response) => response,
        };
        let result = match &response {
            CliMessageResult::ResponseFailed { reason } => Err(reason.clone()),
            _ => Ok(()),
        };
        if !endpoint.acknowledged {
            endpoint.response = Some(response);
        } else {
            self.peer_messaging.cli_replies.remove(recipient);
            if !enqueue_cli_result(&mut self.runtime_io.bus, &client_id, response) {
                return Err(CALLER_DISCONNECTED.to_owned());
            }
        }
        result
    }

    /// Queue the durable ACK before exposing any already-submitted response.
    pub(super) fn acknowledge_cli_message(
        &mut self,
        connection: &tau_proto::ConnectionId,
        message_id: tau_proto::AgentMessageId,
        recipient_id: AgentId,
    ) {
        if !enqueue_cli_result(
            &mut self.runtime_io.bus,
            connection,
            CliMessageResult::Delivered {
                message_id,
                recipient_id,
            },
        ) {
            self.peer_messaging
                .cli_replies
                .retain(|_, endpoint| &endpoint.connection != connection);
            return;
        }
        let Some((address, endpoint)) = self
            .peer_messaging
            .cli_replies
            .iter_mut()
            .find(|(_, endpoint)| &endpoint.connection == connection)
        else {
            return;
        };
        // Replay the bounded correction prefix before any buffered terminal.
        if (1..=endpoint.failures.min(MAX_CORRECTIONS))
            .any(|correction| !send_correction(&mut self.runtime_io.bus, connection, correction))
        {
            let address = address.clone();
            self.peer_messaging.cli_replies.remove(&address);
            return;
        }
        endpoint.acknowledged = true;
        if let Some(message) = endpoint.response.take() {
            let address = address.clone();
            self.peer_messaging.cli_replies.remove(&address);
            let _ = enqueue_cli_result(&mut self.runtime_io.bus, connection, message);
        }
    }
}

/// A successful route lookup does not mean the writer accepted the frame.
fn enqueue_cli_result(
    bus: &mut EventBus,
    connection: &tau_proto::ConnectionId,
    result: CliMessageResult,
) -> bool {
    bus.send_to(
        connection,
        None,
        HarnessOutputMessage::CliMessageResult(result),
    )
    .is_ok_and(|report| !report.delivered_to.is_empty())
}

/// Protocol 29.61 callers intentionally skip progress without losing the reply.
fn send_correction(
    bus: &mut EventBus,
    connection: &tau_proto::ConnectionId,
    correction: u8,
) -> bool {
    if bus
        .protocol_version(connection)
        .is_some_and(|version| version < tau_proto::ProtocolVersion::new(29, 62))
    {
        return true;
    }
    enqueue_cli_result(
        bus,
        connection,
        CliMessageResult::CorrectionRequested { correction },
    )
}
