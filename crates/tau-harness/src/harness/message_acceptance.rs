//! Directed canonical acceptance; no journal barrier or independent tombstone.

use tau_proto::channel_route::{ChannelRouteOutcome, NativeBaseKind, NativeBaseWitness};
use tau_proto::{
    MessageAcceptanceMode, MessageAcceptanceOutcome as Outcome, MessageAcceptanceRequest,
    MessageAcceptanceResult,
};

use super::*;

/// Private attempt authority captured before asynchronous interception.
#[derive(Clone)]
pub(crate) struct PendingMessageAcceptance {
    /// Original native receiving endpoint and optional delegation generation.
    authority: Option<super::channel_route::SelectionAuthority>,
    /// Immutable submitted fact, including opaque CBOR which lacks reflexive
    /// equality.
    pub(super) original: Box<Event>,
    /// Native authority for a mutation or confirmed send.
    directed: Option<super::channel_route::DirectedBasis>,
    /// Opt-in exact endpoint fence, never part of message identity or authority
    /// on replay.
    endpoint: Option<tau_proto::channel_route::RouteEndpoint>,
    /// Attempt policy, deliberately absent from the canonical fact and digest.
    mode: MessageAcceptanceMode,
    /// Exact requesting connection, never a publisher-wide broadcast address.
    source: tau_proto::ConnectionId,
    /// Fresh caller-owned correlation for this attempt.
    request_id: String,
    /// Configured instance identity; reconnects cannot inherit pending
    /// authority.
    instance_id: tau_proto::ExtensionInstanceId,
    /// Exact session and generation captured on frame admission.
    pub(super) admission: ExtensionFrameAdmission,
}

impl Harness {
    /// Authenticate and project before entering ordinary canonical publication.
    pub(super) fn handle_message_acceptance_request(
        &mut self,
        source: &tau_proto::ConnectionId,
        request: MessageAcceptanceRequest,
        admission: ExtensionFrameAdmission,
    ) {
        self.accept_bridge_message(source, request, admission, None, None, None);
    }

    /// Preserve the original selection through asynchronous publication.
    /// Changing the rule neither reroutes old input nor makes a replacement
    /// loaded worker the original target.
    pub(super) fn handle_pinned_acceptance(
        &mut self,
        source: &tau_proto::ConnectionId,
        mut pinned: tau_proto::channel_route::PinnedMessageAcceptance,
        admission: ExtensionFrameAdmission,
    ) {
        if !self
            .runtime_io
            .bus
            .protocol_version(source)
            .is_some_and(|v| v.supports_channel_routes())
        {
            return;
        }
        if pinned.connection != *source
            || pinned.request.report.agent_id.as_str() != pinned.endpoint.member.agent.as_str()
            || pinned.request.report.source_locator.is_none()
        {
            self.send_message_acceptance_result(
                source,
                pinned.request.request_id,
                Outcome::Rejected {
                    reason: "invalid pinned target, source or connection".into(),
                },
            );
            return;
        }
        // Separate resource evidence from endpoint identity. Old bridges
        // may omit it; ordinary delivery still follows the original pin.
        let origin = pinned.endpoint.route_origin.take();
        let binding = if let Some(pin) = &pinned.reconciliation {
            let binding = self
                .runtime_io
                .bus
                .protocol_version(source)
                .filter(|v| v.supports_native_reconciliation())
                .and_then(|_| self.extensions.entries.get(source))
                .and_then(|entry| {
                    self.pinned_native_binding(
                        source,
                        &(
                            tau_proto::MessagePublisherId::from_extension_name(&entry.name),
                            pinned.request.report.message_id.clone(),
                        ),
                        &pinned.endpoint,
                        pin,
                        pinned.request.mode,
                    )
                });
            if binding.is_none() {
                self.send_message_acceptance_result(
                    source,
                    pinned.request.request_id,
                    Outcome::Unknown {
                        reason: "native evidence no longer current".into(),
                    },
                );
                return;
            }
            binding
        } else {
            None
        };
        let authority = pinned.reconciliation.as_ref().and_then(|pin| {
            let entry = self.extensions.entries.get(source)?;
            self.native_selection_authority(
                &(
                    tau_proto::MessagePublisherId::from_extension_name(&entry.name),
                    pinned.request.report.message_id.clone(),
                ),
                pin,
            )
        });
        pinned.endpoint.route_origin = origin;
        self.accept_bridge_message(
            source,
            pinned.request,
            admission,
            Some(pinned.endpoint),
            binding,
            authority,
        );
    }

    fn accept_bridge_message(
        &mut self,
        source: &tau_proto::ConnectionId,
        request: MessageAcceptanceRequest,
        admission: ExtensionFrameAdmission,
        endpoint: Option<tau_proto::channel_route::RouteEndpoint>,
        binding: Option<tau_proto::channel_route::NativeAcceptanceBinding>,
        authority: Option<super::channel_route::SelectionAuthority>,
    ) {
        let refusal = |reason: &str| Outcome::Rejected {
            reason: reason.to_owned(),
        };
        let Some(entry) = self.extensions.entries.get(source) else {
            self.send_message_acceptance_result(
                source,
                request.request_id,
                refusal("not a configured message bridge"),
            );
            return;
        };
        if !entry
            .peer_capabilities
            .contains(&tau_proto::PeerCapability::MessageBridge)
            || request.request_id.is_empty()
            || request.request_id.len() > 128
            || request.session_id != self.session_runtime.current_session_id
        {
            self.send_message_acceptance_result(
                source,
                request.request_id,
                refusal("unauthorized or invalid acceptance request"),
            );
            return;
        }
        let mut message =
            request
                .report
                .with_publisher(tau_proto::MessagePublisherId::from_extension_name(
                    &entry.name,
                ));
        message.idempotent_acceptance = true;
        message.native_binding = binding;
        let mut endpoint = endpoint;
        message.route_origin = endpoint.as_mut().and_then(|e| e.route_origin.take());
        let instance_id = entry.instance_id;
        message.message_options = self
            .message_option_names(source, &message)
            .unwrap_or_default();
        let event = Event::MessageDelivered(message);
        let pending = PendingMessageAcceptance {
            original: Box::new(event.clone()),
            authority,
            directed: None,
            endpoint,
            mode: request.mode,
            source: source.clone(),
            request_id: request.request_id,
            instance_id,
            admission,
        };
        if !matches!(tau_proto::project_message_fact(&event), Some(Ok(_))) {
            self.finish_message_acceptance(
                &pending,
                refusal("message cannot be projected as recipient input"),
            );
            return;
        }
        self.enqueue_message_acceptance(event, pending);
    }

    /// Recheck authority and retained identity at the serialized final commit.
    pub(super) fn admit_message_acceptance(
        &mut self,
        pending: &PendingMessageAcceptance,
        event: &Event,
    ) -> bool {
        if let Some(basis) = &pending.directed {
            if self.directed_basis_is_current(basis, &pending.source)
                && self.extension_frame_admission_is_current(&pending.admission)
                && !self.ui_runtime.shutdown_requested
                && !self.session_runtime.shutdown_published
                && self
                    .extensions
                    .entries
                    .get(&pending.source)
                    .is_some_and(|entry| {
                        entry.instance_id == pending.instance_id
                            && entry.state == ExtensionState::Ready
                            && entry
                                .peer_capabilities
                                .contains(&tau_proto::PeerCapability::MessageBridge)
                    })
            {
                return true;
            }
            self.send_directed_disposition(pending, ChannelRouteOutcome::Unknown);
            return false;
        }
        if let Some(endpoint) = &pending.endpoint
            && self.route_endpoint(&endpoint.member.agent).as_ref() != Some(endpoint)
        {
            self.finish_message_acceptance(
                pending,
                Outcome::Unknown {
                    reason: "original route endpoint is no longer current".into(),
                },
            );
            return false;
        }
        let reason = if !self.extension_frame_admission_is_current(&pending.admission)
            || self.session_runtime.shutdown_published
            || !self
                .extensions
                .entries
                .get(&pending.source)
                .is_some_and(|entry| {
                    entry.instance_id == pending.instance_id
                        && entry.state != ExtensionState::Disconnected
                        && entry
                            .peer_capabilities
                            .contains(&tau_proto::PeerCapability::MessageBridge)
                }) {
            Some("acceptance authority is no longer current")
        } else if let Event::MessageDelivered(message) = event {
            let target = message.agent_id.as_str().parse::<AgentId>().ok();
            if !target.as_ref().is_some_and(|target| {
                let registry = &self.agent_runtime.agent_registry;
                registry
                    .agent_routes
                    .get(target)
                    .and_then(|cid| registry.agents.get(cid))
                    .is_some_and(|agent| {
                        !agent.dispatch.terminating
                            && agent.identity.session_id == self.session_runtime.current_session_id
                            && agent.identity.agent_id.as_deref() == Some(target.as_str())
                    })
                    && registry.roster_loaded.contains(target)
                    && !registry.pending_operator_unloads.contains_key(target)
                    && self.session_runtime.agent_store.agent(target).is_some()
            }) {
                self.finish_message_acceptance(
                    pending,
                    Outcome::Unknown {
                        reason: "authoritative recipient history is unavailable".to_owned(),
                    },
                );
                return false;
            }
            let tree = target
                .as_ref()
                .and_then(|id| self.session_runtime.agent_store.agent(id));
            let existing = tree.and_then(|tree| tree.message_acceptance_matches(message));
            if !self.native_binding_is_current(
                message,
                pending.authority.as_ref().map(|a| a.selection),
                existing.is_some(),
            ) {
                self.finish_message_acceptance(
                    pending,
                    Outcome::Unknown {
                        reason: "original native evidence no longer identifies one base".into(),
                    },
                );
                return false;
            }
            if let Some((matches, _)) = existing {
                let native_matches = message.native_binding.as_ref().is_none_or(|binding| {
                    tree.is_some_and(|tree| {
                        tree.has_native_acceptance(
                            &message.publisher_extension_id,
                            &message.message_id,
                            binding,
                        )
                    })
                });
                let outcome = if !native_matches {
                    Outcome::Unknown {
                        reason: "retained acceptance lacks the original native binding".into(),
                    }
                } else if matches {
                    Outcome::Accepted { duplicate: true }
                } else {
                    Outcome::Rejected {
                        reason: "message ID already accepted with different content".to_owned(),
                    }
                };
                let witness = if matches!(outcome, Outcome::Accepted { .. }) {
                    pending.endpoint.as_ref().and_then(|endpoint| {
                        self.live_delivered_witness(&pending.source, endpoint, message)
                    })
                } else {
                    None
                };
                self.send_acceptance_with_witness(
                    &pending.source,
                    pending.request_id.clone(),
                    outcome,
                    witness,
                );
                return false;
            } else if pending.mode == MessageAcceptanceMode::ExistingOnly {
                Some("no matching retained acceptance; new input is disabled for this attempt")
            } else {
                None
            }
        } else {
            Some("acceptance lost its canonical message")
        };
        if let Some(reason) = reason {
            self.finish_message_acceptance(
                pending,
                Outcome::Rejected {
                    reason: reason.to_owned(),
                },
            );
            false
        } else {
            true
        }
    }

    /// Confirm canonical ownership after normal fold, broadcast and wake
    /// handling.
    pub(super) fn complete_message_acceptance(
        &mut self,
        pending: &PendingMessageAcceptance,
        event: &Event,
        append: tau_core::AgentAppendOutcome,
    ) {
        if let Some(basis) = &pending.directed {
            let outcome = self.confirm_directed_append(basis, &pending.source, event, &append);
            self.send_directed_disposition(pending, outcome);
            return;
        }
        let accepted = if let Event::MessageDelivered(message) = event {
            message
                .agent_id
                .as_str()
                .parse::<AgentId>()
                .ok()
                .and_then(|id| self.session_runtime.agent_store.agent(&id))
                .and_then(|tree| tree.message_acceptance_matches(message))
                .is_some_and(|(matches, _)| matches)
        } else {
            false
        };
        if accepted && let Some(generation) = pending.authority.as_ref().and_then(|a| a.generation)
        {
            self.record_route_hit(generation);
        }
        let witness = match (accepted, event, &pending.endpoint, &pending.authority) {
            (true, Event::MessageDelivered(m), Some(endpoint), Some(authority)) => self
                .issue_live_base(
                    NativeBaseWitness {
                        observation: append.observation_id,
                        kind: NativeBaseKind::Delivered,
                        publisher: m.publisher_extension_id.clone(),
                        message_id: m.message_id.clone(),
                        session: pending.admission.session_id.clone(),
                        connection: pending.source.clone(),
                        endpoint: endpoint.clone(),
                    },
                    &authority.issuer,
                    append.seq,
                ),
            _ => None,
        };
        self.send_acceptance_with_witness(
            &pending.source,
            pending.request_id.clone(),
            if accepted {
                Outcome::Accepted { duplicate: false }
            } else {
                Outcome::Unknown {
                    reason: "canonical acceptance could not be established".to_owned(),
                }
            },
            witness,
        );
    }

    /// Settle an attempt without consulting any filesystem completion state.
    pub(super) fn finish_message_acceptance(
        &mut self,
        pending: &PendingMessageAcceptance,
        outcome: Outcome,
    ) {
        if pending.directed.is_some() {
            let outcome = match outcome {
                Outcome::Rejected { reason } => ChannelRouteOutcome::Rejected { reason },
                _ => ChannelRouteOutcome::Unknown,
            };
            self.send_directed_disposition(pending, outcome);
            return;
        }
        self.send_message_acceptance_result(&pending.source, pending.request_id.clone(), outcome);
    }

    /// Deliver only to the original connection; a lost response remains
    /// unknown.
    fn send_message_acceptance_result(
        &mut self,
        source: &tau_proto::ConnectionId,
        request_id: String,
        outcome: Outcome,
    ) {
        self.send_acceptance_with_witness(source, request_id, outcome, None);
    }

    /// A reused writer or a new session cannot receive the old attempt's
    /// disposition.
    fn send_directed_disposition(
        &mut self,
        pending: &PendingMessageAcceptance,
        outcome: ChannelRouteOutcome,
    ) {
        if self.extension_frame_admission_is_current(&pending.admission)
            && self
                .extensions
                .entries
                .get(&pending.source)
                .is_some_and(|entry| {
                    entry.instance_id == pending.instance_id && entry.state == ExtensionState::Ready
                })
        {
            self.send_route_outcome(&pending.source, pending.request_id.clone(), outcome);
        }
    }

    fn send_acceptance_with_witness(
        &mut self,
        source: &tau_proto::ConnectionId,
        request_id: String,
        outcome: Outcome,
        witness: Option<NativeBaseWitness>,
    ) {
        let _ = self.runtime_io.bus.send_to(
            source,
            None,
            HarnessOutputMessage::MessageAcceptanceResult(MessageAcceptanceResult {
                witness: witness.map(Box::new),
                request_id,
                outcome,
            }),
        );
    }

    pub(super) fn enqueue_directed_fact(
        &mut self,
        source: &ConnectionId,
        request_id: String,
        admission: ExtensionFrameAdmission,
        basis: super::channel_route::DirectedBasis,
        event: Event,
    ) {
        let entry = self
            .extensions
            .entries
            .get(source)
            .expect("validated Ready bridge");
        let pending = PendingMessageAcceptance {
            endpoint: None,
            authority: None,
            original: Box::new(event.clone()),
            directed: Some(basis),
            mode: MessageAcceptanceMode::ExistingOnly,
            source: source.clone(),
            request_id,
            instance_id: entry.instance_id,
            admission,
        };
        self.enqueue_message_acceptance(event, pending);
    }
}
