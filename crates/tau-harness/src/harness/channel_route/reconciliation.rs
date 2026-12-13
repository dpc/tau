//! Per-key arbitration on the harness thread. Only canonical records survive
//! restart.

use std::collections::{HashMap, HashSet};

use tau_proto::{MessageAcceptanceMode, MessageFactId, MessagePublisherId, ObservationId};

use super::*;

mod backfill;
use backfill::{HistoricalCut, Journal};

type Key = (MessagePublisherId, MessageFactId);

/// One surviving base with corroborated provenance, or a legacy/ambiguous
/// collision.
#[derive(PartialEq)]
enum Candidate {
    Bound(ObservationId, NativeAcceptanceBinding),
    Unverifiable,
}

struct Selection {
    /// Scope frozen for a possible local handoff of the first delivery.
    route_origin: Option<[u8; 32]>,
    /// Bridge connection, endpoint and selection ID are never restored.
    connection: ConnectionId,
    endpoint: RouteEndpoint,
    selection: ObservationId,
    /// Original assignment for source-scoped operations, never recomputed.
    delegation: Option<SelectedDelegation>,
    /// Verified binding copied into the canonical fact only at acceptance.
    binding: NativeAcceptanceBinding,
}

/// A miss is not proof of first use. Neither lookup nor replay publishes.
#[derive(Default)]
pub(super) struct Evidence {
    /// Census only: older deliveries for this not-yet-enrolled publisher were
    /// not indexed. Never manufacture a complete historical negative from that.
    omitted_legacy: HashMap<MessagePublisherId, HistoricalCut>,
    /// Only an explicit reconciled canonical or a live Reconcile enrolls a
    /// publisher.
    publishers: HashMap<MessagePublisherId, Domain>,
    /// All roster journals were available at the current restore cut. Even then
    /// a miss is partial historical evidence and cannot prove first use.
    restored: bool,
}

#[derive(Default)]
struct Domain {
    /// Record pointers, not message bodies or a durable acceptance ledger.
    retained: HashMap<MessageFactId, Candidate>,
    /// Backpressure on exhaustion; never evict an unresolved selection.
    live: HashMap<MessageFactId, Selection>,
    /// Space reserved for live and lost selections only. Ordinary commits
    /// release it.
    uncertain: HashMap<ScopeKey, ScopeReservations>,
}

type ScopeKey = ([u8; 32], [u8; 32]);

#[derive(Default)]
struct ScopeReservations {
    /// Outstanding first selections in this installation and namespace.
    live: usize,
    /// Lost, unpublished keys. Saturation closes only this namespace to new
    /// keys.
    lost: HashSet<MessageFactId>,
    closed: bool,
}

impl Harness {
    pub(in crate::harness) fn native_history_incomplete(&mut self) {
        self.native_evidence().restored = false;
    }

    pub(in crate::harness) fn finish_native_restore(&mut self) {
        self.native_evidence().restored = true;
    }

    pub(in crate::harness) fn enroll_restored_native_publisher(&mut self, event: &Event) {
        let routes = &mut self.extensions.channel_routes;
        routes.bind(self.session_runtime.current_session_generation);
        routes
            .evidence
            .enroll(&self.session_runtime.current_session_id, event);
    }

    fn native_evidence(&mut self) -> &mut Evidence {
        let routes = &mut self.extensions.channel_routes;
        routes.bind(self.session_runtime.current_session_generation);
        &mut routes.evidence
    }

    /// Fold only a committed delivery. Multiple distinct facts are ambiguous,
    /// including an unmarked legacy delivery with the same publisher and ID.
    pub(in crate::harness) fn observe_native_base(
        &mut self,
        agent: &AgentId,
        creation: Option<ObservationId>,
        record: (u64, ObservationId),
        event: &Event,
    ) {
        if matches!(event, Event::MessageDelivered(_)) {
            let routes = &mut self.extensions.channel_routes;
            routes.bind(self.session_runtime.current_session_generation);
            routes.evidence.observe(
                &self.session_runtime.current_session_id,
                agent,
                creation,
                record,
                event,
            );
        }
    }

    /// Merge a lease-validated imported history before the member becomes
    /// eligible.
    pub(in crate::harness) fn observe_imported_native_history(&mut self, agent: &AgentId) {
        let routes = &mut self.extensions.channel_routes;
        routes.bind(self.session_runtime.current_session_generation);
        if !routes.evidence.restored {
            return;
        } // Cold restore scans its collected roster once.
        let Some(records) = self
            .session_runtime
            .agent_store
            .resident_agent_records(agent)
        else {
            routes.evidence.restored = false;
            return;
        };
        let session = &self.session_runtime.current_session_id;
        let creation = self
            .session_runtime
            .agent_store
            .loaded_agent_creation_record(agent)
            .map(|r| r.observation_id);
        routes
            .evidence
            .observe_import(session, agent, creation, records);
    }

    /// Session-only fallback preserves a collision, never acceptance.
    pub(in crate::harness) fn observe_session_native_blocker(&mut self, event: &Event) {
        if let Event::MessageDelivered(m) = event {
            let store = self.native_evidence();
            if let Some(d) = store.publishers.get_mut(&m.publisher_extension_id) {
                d.observe(m.message_id.clone(), Candidate::Unverifiable);
            } else {
                store
                    .omitted_legacy
                    .entry(m.publisher_extension_id.clone())
                    .or_default()
                    .omit(Journal::Session, None, &m.message_id);
            }
        }
    }

    pub(super) fn reconcile_occurrence(
        &mut self,
        source: &ConnectionId,
        instance: &tau_proto::ExtensionName,
        resource: &RouteResource,
        occurrence: &NativeOccurrence,
        intent: ReconciliationIntent,
        intake: bool,
    ) -> ChannelRouteOutcome {
        use ChannelRouteOutcome as Out;
        if occurrence.message_id.as_str().is_empty() || occurrence.message_id.as_str().len() > 256 {
            return Out::Rejected {
                reason: "invalid native base ID".into(),
            };
        }
        let publisher = MessagePublisherId::from_extension_name(instance);
        let key = occurrence.message_id.clone();
        if !self.native_evidence().restored || !self.backfill_ready(&publisher) {
            return Out::Unknown;
        }
        self.native_evidence()
            .publishers
            .entry(publisher.clone())
            .or_default();
        let evidence = &self.extensions.channel_routes.evidence.publishers[&publisher];
        let installation = installation_digest(&resource.scope);
        if let Some(candidate) = evidence.retained.get(&key) {
            let Candidate::Bound(observation, binding) = candidate else {
                return Out::Unknown;
            };
            if binding.installation != installation || binding.namespace != occurrence.namespace {
                return Out::Unknown;
            }
            if binding.content != occurrence.content {
                return conflict();
            }
            let Some(endpoint) = self
                .route_endpoint(&binding.member.agent)
                .filter(|e| e.member == binding.member)
            else {
                return Out::Unknown;
            };
            return Out::Reconciled {
                endpoint,
                connection: source.clone(),
                owner: ReconciledOwner::Retained {
                    observation: *observation,
                },
            };
        }
        if let Some(s) = evidence.live.get(&key) {
            if s.binding.installation != installation
                || s.binding.namespace != occurrence.namespace
                || &s.connection != source
            {
                return Out::Unknown;
            }
            if s.binding.content != occurrence.content {
                return conflict();
            }
            if self.route_endpoint(&s.endpoint.member.agent).as_ref() != Some(&s.endpoint) {
                return Out::Unknown;
            }
            return selected(s);
        }
        if intent != ReconciliationIntent::ProvenFirst
            || evidence.live.len() >= 1024
            || !evidence.can_reserve((installation, occurrence.namespace), &key)
        {
            return Out::Unknown;
        }
        let (endpoint, delegation) =
            match self.select_native_channel(source, instance, resource, intake) {
                Out::Ordinary { endpoint, .. } => (endpoint, None),
                Out::Assigned {
                    target,
                    issuer,
                    generation,
                    ..
                } => (target, Some(SelectedDelegation { issuer, generation })),
                other => return other,
            };
        let s = Selection {
            route_origin: self.route_origin(source, resource, &endpoint.member),
            delegation,
            connection: source.clone(),
            binding: NativeAcceptanceBinding {
                installation,
                session: self.session_runtime.current_session_id.clone(),
                member: endpoint.member.clone(),
                namespace: occurrence.namespace,
                content: occurrence.content,
            },
            endpoint,
            selection: ObservationId::random(),
        };
        let result = selected(&s);
        self.native_evidence()
            .publishers
            .get_mut(&publisher)
            .expect("enrolled")
            .reserve(key, s);
        result
    }

    /// Freeze the original receiving authority before the live selection is
    /// consumed.
    pub(in crate::harness) fn native_selection_authority(
        &self,
        key: &Key,
        pin: &ReconciliationPin,
    ) -> Option<(RouteEndpoint, Option<ObservationId>)> {
        let ReconciliationPin::Selected { selection } = pin else {
            return None;
        };
        let original = self
            .extensions
            .channel_routes
            .evidence
            .publishers
            .get(&key.0)?
            .live
            .get(&key.1)?;
        (original.selection == *selection).then(|| match &original.delegation {
            Some(d) => (d.issuer.clone(), Some(d.generation)),
            None => (original.endpoint.clone(), None),
        })
    }

    /// Verify the exact folded create remains unambiguous at the publication
    /// cut.
    pub(super) fn original_delivery(
        &self,
        publisher: &MessagePublisherId,
        id: &MessageFactId,
        member: &RouteMember,
    ) -> Option<ObservationId> {
        let evidence = &self.extensions.channel_routes.evidence;
        if !evidence.restored || evidence.omitted_legacy.contains_key(publisher) {
            return None;
        }
        let Candidate::Bound(obs, b) = evidence.publishers.get(publisher)?.retained.get(id)? else {
            return None;
        };
        (&b.member == member && b.session == self.session_runtime.current_session_id)
            .then_some(*obs)
    }

    /// Resolve the private pin on its original recipient before publication.
    pub(in crate::harness) fn pinned_native_binding(
        &self,
        source: &ConnectionId,
        key: &Key,
        endpoint: &RouteEndpoint,
        pin: &ReconciliationPin,
        mode: MessageAcceptanceMode,
    ) -> Option<NativeAcceptanceBinding> {
        let store = &self.extensions.channel_routes.evidence;
        let evidence = store.publishers.get(&key.0)?;
        if !store.restored
            || store.omitted_legacy.contains_key(&key.0)
            || self.route_endpoint(&endpoint.member.agent).as_ref() != Some(endpoint)
        {
            return None;
        }
        match pin {
            ReconciliationPin::Selected { selection } => {
                let s = evidence.live.get(&key.1)?;
                (s.selection == *selection && s.connection == *source && &s.endpoint == endpoint)
                    .then(|| s.binding.clone())
            }
            ReconciliationPin::Retained { observation } => {
                let Candidate::Bound(id, b) = evidence.retained.get(&key.1)? else {
                    return None;
                };
                (mode == MessageAcceptanceMode::ExistingOnly
                    && id == observation
                    && endpoint.member == b.member)
                    .then(|| b.clone())
            }
        }
    }

    /// Serialized commit may observe an identical concurrent create, but never
    /// a replacement.
    pub(in crate::harness) fn native_binding_is_current(
        &self,
        m: &tau_proto::MessageDelivered,
    ) -> bool {
        let Some(b) = &m.native_binding else {
            return true;
        };
        let key = &m.message_id;
        let store = &self.extensions.channel_routes.evidence;
        let Some(e) = store.publishers.get(&m.publisher_extension_id) else {
            return false;
        };
        store.restored
            && !store.omitted_legacy.contains_key(&m.publisher_extension_id)
            && match e.retained.get(key) {
                Some(Candidate::Bound(_, existing)) => existing == b,
                Some(Candidate::Unverifiable) => false,
                None => e.live.get(key).is_some_and(|s| &s.binding == b),
            }
    }
}

fn selected(s: &Selection) -> ChannelRouteOutcome {
    let mut endpoint = s.endpoint.clone();
    endpoint.route_origin = s.route_origin.map(Box::new);
    ChannelRouteOutcome::Reconciled {
        connection: s.connection.clone(),
        endpoint,
        owner: ReconciledOwner::Selected {
            delegation: s.delegation.clone(),
            selection: s.selection,
        },
    }
}

fn conflict() -> ChannelRouteOutcome {
    ChannelRouteOutcome::Rejected {
        reason: "native ID has different immutable content".into(),
    }
}

impl Domain {
    fn can_reserve(&self, scope: ScopeKey, id: &MessageFactId) -> bool {
        self.uncertain
            .get(&scope)
            .map_or(self.uncertain.len() < 1024, |state| {
                !state.closed && !state.lost.contains(id)
            })
    }
    fn reserve(&mut self, key: MessageFactId, s: Selection) {
        let scope = (s.binding.installation, s.binding.namespace);
        self.uncertain.entry(scope).or_default().live += 1;
        self.live.insert(key, s);
    }
    /// A dead pin releases live capacity, but its key cannot become fresh
    /// again.
    fn retire_where(&mut self, retire: impl Fn(&Selection) -> bool) {
        self.live.retain(|id, s| {
            if !retire(s) {
                return true;
            }
            let state = self
                .uncertain
                .get_mut(&(s.binding.installation, s.binding.namespace))
                .expect("reserved scope");
            state.live -= 1;
            if !state.closed && state.lost.len() < 1024 {
                state.lost.insert(id.clone());
            } else {
                state.closed = true;
                state.lost.clear();
            }
            false
        });
    }
    fn observe(&mut self, key: MessageFactId, candidate: Candidate) {
        if let Some(s) = self.live.remove(&key) {
            let scope = (s.binding.installation, s.binding.namespace);
            let state = self.uncertain.get_mut(&scope).expect("reserved scope");
            state.live -= 1;
            if state.live == 0 && !state.closed && state.lost.is_empty() {
                self.uncertain.remove(&scope);
            }
        }
        self.retained
            .entry(key)
            .and_modify(|old| {
                if *old != candidate {
                    *old = Candidate::Unverifiable;
                }
            })
            .or_insert(candidate);
    }
}

fn installation_digest(scope: &NativeScope) -> [u8; 32] {
    let mut h = blake3::Hasher::new_derive_key("tau.native-occurrence.installation.v1");
    for component in scope.installation() {
        h.update(&(component.len() as u64).to_le_bytes());
        h.update(component.as_bytes());
    }
    *h.finalize().as_bytes()
}
impl Evidence {
    fn enroll(&mut self, session: &tau_proto::SessionId, event: &Event) {
        if let Event::MessageDelivered(m) = event
            && m.idempotent_acceptance
            && m.native_binding
                .as_ref()
                .is_some_and(|b| &b.session == session)
        {
            self.publishers
                .entry(m.publisher_extension_id.clone())
                .or_default();
        }
    }

    fn observe(
        &mut self,
        session: &tau_proto::SessionId,
        agent: &AgentId,
        creation: Option<ObservationId>,
        record: (u64, ObservationId),
        event: &Event,
    ) {
        let Event::MessageDelivered(m) = event else {
            return;
        };
        if foreign_delivery(m, session, agent, creation) {
            return;
        }
        let Some(evidence) = self.publishers.get_mut(&m.publisher_extension_id) else {
            self.omitted_legacy
                .entry(m.publisher_extension_id.clone())
                .or_default()
                .omit(
                    Journal::Agent(agent.clone(), creation),
                    Some(record),
                    &m.message_id,
                );
            return;
        };
        let key = m.message_id.clone();
        let candidate = m
            .native_binding
            .as_ref()
            .filter(|b| {
                m.idempotent_acceptance
                    && &b.session == session
                    && &b.member.agent == agent
                    && m.agent_id.as_str() == agent.as_str()
                    && Some(b.member.creation) == creation
            })
            .map_or(Candidate::Unverifiable, |b| {
                Candidate::Bound(record.1, b.clone())
            });
        evidence.observe(key, candidate);
    }

    pub(super) fn disconnect(&mut self, connection: &ConnectionId) {
        for d in self.publishers.values_mut() {
            d.retire_where(|s| &s.connection == connection);
        }
    }
    pub(super) fn unload(&mut self, agent: &AgentId) {
        for d in self.publishers.values_mut() {
            d.retire_where(|s| &s.endpoint.member.agent == agent);
        }
    }
}

/// A marked occurrence proven to belong to another session is not a local
/// collision.
fn foreign_delivery(
    m: &tau_proto::MessageDelivered,
    session: &tau_proto::SessionId,
    agent: &AgentId,
    creation: Option<ObservationId>,
) -> bool {
    m.idempotent_acceptance
        && m.native_binding.as_ref().is_some_and(|b| {
            &b.session != session
                && &b.member.agent == agent
                && Some(b.member.creation) == creation
                && m.agent_id.as_str() == agent.as_str()
        })
}
