//! Connection-owned base receipts, independent of current route policy.

use super::*;

/// Original authority captured independently of the interceptable event.
#[derive(Clone)]
pub(in crate::harness) enum DirectedBasis {
    Mutation(Box<NativeBaseWitness>),
    Sent {
        attempt: tau_proto::ObservationId,
        actor: RouteEndpoint,
        authority: RouteEndpoint,
    },
}

/// A base is installed only on a successful live append, never on replay.
pub(super) struct LiveBase {
    /// Exact sequence in this recipient's journal, assigned in the same append.
    seq: tau_core::PersistedAgentEventSeq,
    /// Exact configured extension incarnation which confirmed this base.
    instance: tau_proto::ExtensionInstanceId,
    /// Exact committed fact and recipient.
    pub(super) witness: NativeBaseWitness,
    /// Original native source owner (which may differ from the worker).
    pub(super) authority: RouteEndpoint,
}

impl Harness {
    pub(in crate::harness) fn directed_basis_is_current(
        &self,
        basis: &DirectedBasis,
        source: &ConnectionId,
    ) -> bool {
        match basis {
            DirectedBasis::Mutation(base) => self.live_base_current(base, source),
            DirectedBasis::Sent {
                attempt,
                actor,
                authority,
            } => self.submitted_sent_is_current(source, *attempt, actor, authority),
        }
    }

    pub(in crate::harness) fn confirm_directed_append(
        &mut self,
        basis: &DirectedBasis,
        source: &ConnectionId,
        event: &Event,
        append: &tau_core::AgentAppendOutcome,
    ) -> ChannelRouteOutcome {
        let observation = append.observation_id;
        let witness = match (basis, event) {
            (
                DirectedBasis::Sent {
                    actor, authority, ..
                },
                Event::MessageSent(m),
            ) => self
                .issue_live_base(
                    NativeBaseWitness {
                        kind: NativeBaseKind::Sent,
                        session: self.session_runtime.current_session_id.clone(),
                        endpoint: actor.clone(),
                        connection: source.clone(),
                        publisher: m.publisher_extension_id.clone(),
                        message_id: m.message_id.clone(),
                        observation,
                    },
                    authority,
                    append.seq,
                )
                .map(Box::new),
            _ => None,
        };
        ChannelRouteOutcome::Published {
            observation,
            witness,
        }
    }

    fn native_base_is_retained(
        &self,
        base: &NativeBaseWitness,
        seq: tau_core::PersistedAgentEventSeq,
    ) -> bool {
        match base.kind {
            NativeBaseKind::Delivered => {
                self.original_delivery(&base.publisher, &base.message_id, &base.endpoint.member)
                    == Some(base.observation)
            }
            NativeBaseKind::Sent => {
                let store = &self.session_runtime.agent_store;
                let agent = &base.endpoint.member.agent;
                if let Some(records) = store.resident_agent_records(agent) {
                    return usize::try_from(seq.get()).ok().and_then(|i| records.get(i)).is_some_and(|r|
                        r.observation_id == base.observation && matches!(&r.event, Event::MessageSent(m) if m.publisher_extension_id == base.publisher && m.message_id == base.message_id && m.agent_id.as_str() == agent.as_str()));
                }
                // Eviction drops only the cache. The live append receipt pins
                // an immutable record in the same uninterrupted
                // journal/runtime.
                store.agent_history_is_evicted(agent)
                    && store
                        .agent(agent)
                        .is_some_and(|tree| seq.get() < tree.next_event_seq().get())
            }
        }
    }

    pub(in crate::harness) fn issue_live_base(
        &mut self,
        base: NativeBaseWitness,
        authority: &RouteEndpoint,
        seq: tau_core::PersistedAgentEventSeq,
    ) -> Option<NativeBaseWitness> {
        if !self
            .runtime_io
            .bus
            .protocol_version(&base.connection)
            .is_some_and(tau_proto::ProtocolVersion::supports_directed_message_facts)
            || self.route_endpoint(&authority.member.agent).as_ref() != Some(authority)
            || self.route_endpoint(&base.endpoint.member.agent).as_ref() != Some(&base.endpoint)
            || !self.native_base_is_retained(&base, seq)
        {
            return None;
        }
        let instance = self
            .extensions
            .entries
            .get(&base.connection)
            .filter(|e| e.state == ExtensionState::Ready)?
            .instance_id;
        let catalog = self
            .extensions
            .channel_routes
            .catalogs
            .entry(base.connection.clone())
            .or_default();
        // Acceptance still succeeds under pressure. Retiring a receipt frees a
        // slot without transferring native authority to a later connection.
        if catalog.bases.len() >= 4096 {
            return None;
        }
        catalog.bases.insert(
            base.observation,
            LiveBase {
                seq,
                instance,
                witness: base.clone(),
                authority: authority.clone(),
            },
        );
        Some(base)
    }

    pub(in crate::harness) fn live_delivered_witness(
        &self,
        source: &ConnectionId,
        endpoint: &RouteEndpoint,
        message: &tau_proto::MessageDelivered,
    ) -> Option<NativeBaseWitness> {
        let observation = self.original_delivery(
            &message.publisher_extension_id,
            &message.message_id,
            &endpoint.member,
        )?;
        let base = &self
            .extensions
            .channel_routes
            .catalogs
            .get(source)?
            .bases
            .get(&observation)?
            .witness;
        self.live_base_current(base, source).then(|| base.clone())
    }

    pub(in crate::harness) fn live_base_current(
        &self,
        base: &NativeBaseWitness,
        source: &ConnectionId,
    ) -> bool {
        self.extensions
            .channel_routes
            .catalogs
            .get(source)
            .and_then(|c| c.bases.get(&base.observation))
            .is_some_and(|live| {
                &live.witness == base
                    && self.extensions.entries.get(source).is_some_and(|e| {
                        e.state == ExtensionState::Ready && e.instance_id == live.instance
                    })
                    && &base.connection == source
                    && self.session_runtime.current_session_id == base.session
                    && self.route_endpoint(&base.endpoint.member.agent).as_ref()
                        == Some(&base.endpoint)
                    && self.route_endpoint(&live.authority.member.agent).as_ref()
                        == Some(&live.authority)
                    && self.native_base_is_retained(base, live.seq)
            })
    }

    pub(super) fn start_directed_fact(
        &mut self,
        source: &ConnectionId,
        req: ChannelRouteRequest,
        admission: &ExtensionFrameAdmission,
        instance: &tau_proto::ExtensionName,
    ) {
        use ChannelRouteOutcome as Out;
        let outcome = if !self
            .runtime_io
            .bus
            .protocol_version(source)
            .is_some_and(tau_proto::ProtocolVersion::supports_directed_message_facts)
        {
            Out::Rejected {
                reason: "directed native facts require protocol 29.16".into(),
            }
        } else {
            match req.operation {
                ChannelRouteOperation::RetireBase { base } => {
                    if let Some(catalog) = self.extensions.channel_routes.catalogs.get_mut(source)
                        && catalog
                            .bases
                            .get(&base.observation)
                            .is_some_and(|b| &b.witness == base.as_ref())
                    {
                        catalog.bases.remove(&base.observation);
                    }
                    Out::Updated
                }
                ChannelRouteOperation::PublishMutation { base, report } => {
                    if !self.live_base_current(&base, source) {
                        Out::Unknown
                    } else if let Some(event) = canonical_mutation(*report, &base, instance) {
                        self.enqueue_directed_fact(
                            source,
                            req.request_id,
                            admission.clone(),
                            DirectedBasis::Mutation(base),
                            event,
                        );
                        return;
                    } else {
                        Out::Rejected {
                            reason: "native mutation does not match its committed base".into(),
                        }
                    }
                }
                ChannelRouteOperation::PublishSent { attempt, report } => {
                    let publisher = tau_proto::MessagePublisherId::from_extension_name(instance);
                    let event = Event::MessageSentReported(*report)
                        .into_stamped_canonical_message_fact(publisher);
                    match event {
                        Some(Event::MessageSent(report)) if !report.message_id.as_str().is_empty() && !report.text.is_empty() => {
                            let event = Event::MessageSent(report);
                            if !matches!(tau_proto::project_message_fact(&event), Some(Ok(_))) {
                                Out::Rejected {reason:"invalid confirmed native message".into()}
                            } else if let Some(basis) = self.take_sent_basis(source, attempt, event.message_agent_target().expect("typed Sent target")) {
                                self.enqueue_directed_fact(source,req.request_id,admission.clone(),basis,event);
                                return;
                            } else { Out::Unknown }
                        }
                        _ => Out::Rejected {reason:"confirmed native message requires a publisher, content and stable base ID".into()},
                    }
                }
                _ => unreachable!("directed operation dispatch"),
            }
        };
        self.send_route_outcome(source, req.request_id, outcome);
    }
}

fn canonical_mutation(
    report: NativeMutation,
    base: &NativeBaseWitness,
    instance: &tau_proto::ExtensionName,
) -> Option<Event> {
    let publisher = tau_proto::MessagePublisherId::from_extension_name(instance);
    if publisher != base.publisher {
        return None;
    }
    let reaction = matches!(
        report,
        NativeMutation::ReactionAdded(_) | NativeMutation::ReactionRemoved(_)
    );
    if base.kind == NativeBaseKind::Sent && !reaction {
        return None;
    }
    macro_rules! canonical {
        ($r:expr, $kind:ident) => {{
            let report = $r;
            if report.agent_id.as_str() != base.endpoint.member.agent.as_str()
                || report.target.message_id != base.message_id
                || report.target.publisher_extension_id.as_str() != publisher.as_str()
            {
                return None;
            }
            Event::$kind(report)
        }};
    }
    let event = match report {
        NativeMutation::Edited(r) => canonical!(r, MessageEditedReported),
        NativeMutation::Deleted(r) => canonical!(r, MessageDeletedReported),
        NativeMutation::Moved(r) => canonical!(r, MessageMovedReported),
        NativeMutation::ReactionAdded(r) => canonical!(r, MessageReactionAddedReported),
        NativeMutation::ReactionRemoved(r) => canonical!(r, MessageReactionRemovedReported),
    }
    .into_stamped_canonical_message_fact(publisher)?;
    matches!(tau_proto::project_message_fact(&event), Some(Ok(_))).then_some(event)
}
