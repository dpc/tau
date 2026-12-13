//! Local decisions over peer lanes. External state enters only as an
//! independently observed consent, selection, or exact callback.

use tau_proto::channel_route::RouteMember;
use tau_proto::peer_consent::PeerConsent;
use tau_proto::peer_lane::{PeerLane, PeerLaneAuthority, PeerLaneSelection, PeerMessagePin};
use tau_proto::{AgentId, ExternalAgentMessageRecipient as Recipient, ObservationId, SessionId};

use super::Harness;

/// Frozen sender-local authority used before polling the receiver. The caller
/// supplies a recipient constraint, never the receiver's routing decision.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct PeerSender {
    /// Current local half of the exact connection.
    pub grant: PeerConsent,
    /// Loaded author, independent of who supplied their scoped authority.
    pub actor: RouteMember,
    /// Local load fence across the asynchronous query.
    pub incarnation: u64,
    /// Load fence for the canonical main delegating its ability to send.
    owner_incarnation: u64,
    /// Empty only for a canonical main. A worker freezes the exact scopes
    /// permitted by its local main before asking the peer which recipient it
    /// selected.
    scopes: Vec<(RouteMember, Option<ObservationId>, ObservationId)>,
}

impl Harness {
    /// Read the local current main's half, without creating a main or a link.
    pub(super) fn current_peer_consent(&self, remote: &SessionId) -> Option<&PeerConsent> {
        self.live_peer_grant(remote).map(|(grant, _)| grant)
    }

    fn live_peer_grant(&self, remote: &SessionId) -> Option<(&PeerConsent, u64)> {
        let owner = self.live_consent_owner(self.main_agent_id()?)?;
        let grant = self.peer_intents().iter().find(|c| {
            c.local.peer.session == *remote
                && c.local.owner.session == self.session_runtime.current_session_id
                && c.local.owner.main == owner.member
        })?;
        Some((grant, owner.incarnation))
    }

    /// Return durable identity and live load generation for one eligible actor.
    pub(super) fn peer_member(&self, id: &AgentId) -> Option<(RouteMember, u64)> {
        self.bridge_receiver_candidate(id, None)?;
        let creation = self
            .session_runtime
            .agent_store
            .loaded_agent_creation_record(id)?
            .observation_id;
        let incarnation = self
            .agent_runtime
            .agent_registry
            .agents
            .get(id)?
            .identity
            .runtime_incarnation;
        Some((
            RouteMember {
                agent: id.clone(),
                creation,
            },
            incarnation,
        ))
    }

    /// Stored assignments stay visible while their exact participants are down.
    pub(super) fn peer_lanes(&self) -> &[PeerLane] {
        self.session_runtime
            .store
            .session(self.session_runtime.current_session_id.as_str())
            .map_or(&[], |s| s.peer_lanes())
    }

    /// Select by name before checking liveness: stale exact rules still shadow
    /// the session prefix. Targeted send denials never route incoming messages.
    pub(super) fn inbound_lane(&self, peer: &SessionId, actor: &AgentId) -> Option<&PeerLane> {
        self.peer_lanes()
            .iter()
            .filter(|l| {
                &l.peer == peer && !l.outbound_denial() && l.actor().is_none_or(|id| id == actor)
            })
            .max_by_key(|l| l.actor().is_some())
    }

    /// A prefix can delegate only the pinned main conversation. A more
    /// specific rule or targeted denial can take away that send authority.
    pub(super) fn send_lane_matches(&self, lane: &PeerLane, recipient: &Recipient) -> bool {
        let Some(source) = lane.source() else {
            return false;
        };
        if matches!(recipient, Recipient::Exact(id) if id != &source.agent) {
            return false;
        }
        lane.actor().is_some()
            || (self.inbound_lane(&lane.peer, &source.agent) == Some(lane)
                && !self.peer_lanes().iter().any(|other| {
                    other.peer == lane.peer
                        && other.actor() == Some(&source.agent)
                        && other.denies_worker(&lane.assignment.target.agent)
                }))
    }

    /// Resolve an authenticated actor under this receiver's policy. If a
    /// matching lane is stale, return inactive rather than falling through to
    /// main. Remote requests cannot supply their own target.
    pub(super) fn select_peer_lane(
        &self,
        remote: &PeerConsent,
        actor: &RouteMember,
    ) -> Option<PeerLaneSelection> {
        let (local, owner_incarnation) = self.live_peer_grant(&remote.local.owner.session)?;
        if !local.matches_remote(remote) {
            return None;
        }
        let lane = self.inbound_lane(&remote.local.owner.session, &actor.agent);
        let (target, assignment) = match lane {
            None => (&local.local.owner.main, None),
            Some(lane)
                if lane.assignment.issuer == local.local.owner.main
                    && match &lane.authority {
                        PeerLaneAuthority::Session { .. } => {
                            lane.source() == Some(&remote.local.owner.main)
                                && lane.authority.connection().is_none_or(|pair| {
                                    pair == (local.local.generation, remote.local.generation)
                                })
                                && self.exposes_peer_message(&local.local.owner.main.agent)
                        }
                        PeerLaneAuthority::Denied { .. } => false,
                        PeerLaneAuthority::Connected {
                            source,
                            local_grant,
                            remote_grant,
                            ..
                        } => {
                            source == actor
                                && (*local_grant, *remote_grant)
                                    == (local.local.generation, remote.local.generation)
                        }
                        PeerLaneAuthority::Independent {
                            remote_main,
                            source,
                        } => {
                            source == actor
                                && *remote_main == remote.local.owner.main
                                && self.exposes_peer_message(&local.local.owner.main.agent)
                        }
                    } =>
            {
                (&lane.assignment.target, Some(lane.assignment.generation))
            }
            Some(_) => return None,
        };
        let (member, incarnation) = self.peer_member(&target.agent)?;
        (member == *target).then(|| PeerLaneSelection {
            owner_incarnation,
            target: member,
            incarnation,
            binding: *self
                .peer_messaging
                .lane_binding
                .get_or_init(ObservationId::random),
            assignment,
        })
    }

    pub(super) fn exposes_peer_message(&self, id: &AgentId) -> bool {
        let Some(backing) = self.tool_routing.registry.resolve_provider("message") else {
            return false;
        };
        let message = &backing.tool.name;
        self.tool_identity_is_authorized(message, Some(id))
            && self
                .resolve_enabled_tool_spec_for_agent(
                    self.tool_model_visible_name(&backing.tool),
                    id,
                )
                .is_some_and(|s| &s.name == message)
    }

    /// Resolve only the actual local sender's authority on one exact remote
    /// lane; a saved review approval never supplies that authority.
    pub(super) fn peer_sender(
        &self,
        sender: &AgentId,
        remote: &SessionId,
        constraint: &Recipient,
    ) -> Option<PeerSender> {
        let (grant, owner_incarnation) = self.live_peer_grant(remote)?;
        let (actor, incarnation) = self.peer_member(sender)?;
        if !self.exposes_peer_message(&actor.agent)
            || actor != grant.local.owner.main
                && !self.exposes_peer_message(&grant.local.owner.main.agent)
        {
            return None;
        }
        let mut scopes = Vec::new();
        if actor != grant.local.owner.main {
            for lane in self.peer_lanes().iter().filter(|l| {
                &l.peer == remote
                    && l.assignment.target == actor
                    && l.assignment.issuer == grant.local.owner.main
                    && self.send_lane_matches(l, constraint)
                    && match &l.authority {
                        PeerLaneAuthority::Session { .. } => {
                            l.source() == Some(&grant.local.peer.main)
                                && l.authority
                                    .connection()
                                    .is_none_or(|(id, _)| id == grant.local.generation)
                        }
                        PeerLaneAuthority::Denied { .. } => false,
                        PeerLaneAuthority::Connected { local_grant, .. } => {
                            *local_grant == grant.local.generation
                        }
                        PeerLaneAuthority::Independent { remote_main, .. } => {
                            *remote_main == grant.local.peer.main
                                && (l.source() == Some(remote_main)
                                    || matches!(constraint, Recipient::Exact(_)))
                        }
                    }
            }) {
                scopes.push((
                    lane.source()?.clone(),
                    lane.authority.connection().map(|(_, remote)| remote),
                    lane.assignment.generation,
                ));
            }
            if scopes.is_empty() {
                return None;
            }
        }
        Some(PeerSender {
            owner_incarnation,
            grant: grant.clone(),
            actor,
            incarnation,
            scopes,
        })
    }

    /// A stale local grant must not disclose an attempted message to a new
    /// identity.
    pub(super) fn current_intended_worker(&self, worker: &RouteMember) -> bool {
        self.main_agent_id() != Some(&worker.agent)
            && self
                .peer_member(&worker.agent)
                .is_some_and(|(m, _)| m == *worker)
    }

    /// Check immutable callback evidence against current receiver-local state.
    pub(super) fn accepts_peer_pin(
        &self,
        pin: &PeerMessagePin,
        from: &SessionId,
        sender: &AgentId,
        to: &SessionId,
        constraint: &Recipient,
    ) -> bool {
        let intended_is_live = pin.intended_worker.as_ref().is_none_or(|worker| {
            pin.delegation.is_some()
                && pin.selected.assignment.is_none()
                && pin.selected.target == pin.destination.local.owner.main
                && matches!(constraint, Recipient::Exact(id) if id == &worker.agent)
                && self.current_intended_worker(worker)
        });
        intended_is_live
            && pin.origin.local.owner.session == *from
            && pin.destination.local.owner.session == *to
            && pin.actor.agent == *sender
            && self.current_peer_consent(from) == Some(&pin.destination)
            && self.select_peer_lane(&pin.origin, &pin.actor).as_ref() == Some(&pin.selected)
            && match constraint {
                Recipient::Exact(id) => {
                    accepts_exact(&pin.selected, &pin.destination.local.owner.main, id)
                }
                Recipient::BareEntrypoint => !self.peer_lanes().iter().any(|lane| {
                    lane.peer == *from
                        && lane.source() == Some(&pin.actor)
                        && matches!(&lane.authority, PeerLaneAuthority::Independent { remote_main,source } if source != remote_main)
                }),
            }
    }
}

/// Main names the mailbox. Exact workers constrain an assigned landing.
pub(super) fn accepts_exact(
    selected: &PeerLaneSelection,
    main: &RouteMember,
    id: &AgentId,
) -> bool {
    &main.agent == id
        || &selected.target.agent == id
        || (selected.assignment.is_none() && &selected.target == main)
}

impl PeerSender {
    /// Check the peer's independent choice against the local delegated scope.
    /// An exact recipient can narrow but never choose a remote target.
    pub(super) fn pin(
        &self,
        remote: PeerConsent,
        selected: PeerLaneSelection,
        constraint: &Recipient,
    ) -> Option<PeerMessagePin> {
        if !self.grant.matches_remote(&remote)
            || matches!(constraint, Recipient::Exact(id) if !accepts_exact(&selected, &remote.local.owner.main, id))
        {
            return None;
        }
        let (delegation, intended_worker) = if self.actor == self.grant.local.owner.main {
            (None, None)
        } else {
            let (source, _, generation) = self.scopes.iter().find(|(source, grant, _)| {
                (source == &selected.target
                    || (selected.assignment.is_none()
                        && selected.target == remote.local.owner.main
                        && matches!(constraint,Recipient::Exact(id) if id == &source.agent)))
                    && grant.is_none_or(|id| id == remote.local.generation)
            })?;
            (
                Some(*generation),
                (source != &selected.target).then(|| source.clone()),
            )
        };
        Some(PeerMessagePin {
            owner_incarnation: self.owner_incarnation,
            origin: self.grant.clone(),
            destination: remote,
            actor: self.actor.clone(),
            incarnation: self.incarnation,
            delegation,
            intended_worker,
            selected,
        })
    }
}
