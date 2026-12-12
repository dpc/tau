//! Direct delivery between mains, their delegates or reciprocal worker
//! assignments. The recipient's probe observation pins an eligible landing;
//! only a body-bound callback authorizes a receive.

use tau_proto::peer_consent::PeerEndpoint;
pub(super) use tau_proto::peer_lane::DirectPeerPin as DirectLanding;
use tau_proto::peer_lane::{PeerLaneSelection, PeerMessagePin};
use tau_proto::{ExternalAgentMessageRecipient, ExternalAgentMessageRequest};

use super::Harness;

/// Selection to authenticate and check again at receive publication.
#[derive(Clone, Debug, Eq, PartialEq)]
#[allow(
    clippy::large_enum_variant,
    reason = "pending sends and receives already box the complete selection"
)]
pub(crate) enum Submission {
    Connected(PeerMessagePin),
    Direct(DirectLanding),
}

impl Submission {
    /// Both ends check the same revision before sending or accepting a body.
    pub(super) fn supported_by(
        &self,
        version: tau_proto::ProtocolVersion,
        recipient: &ExternalAgentMessageRecipient,
    ) -> bool {
        let supported = match self {
            Self::Connected(pin) => {
                version.supports_connected_messages()
                    && (pin.intended_worker.is_none() || version.supports_worker_fallback())
            }
            Self::Direct(pin) => pin.supported_by(version),
        };
        supported
            && (self.intended_recipient(recipient).is_none()
                || if self.selected().assignment.is_some() {
                    version.supports_peer_main_delegation()
                } else {
                    version.supports_unassigned_main_delivery()
                })
    }

    /// Preserve the addressed agent only when this authorized landing differs.
    pub(super) fn intended_recipient<'a>(
        &self,
        recipient: &'a ExternalAgentMessageRecipient,
    ) -> Option<&'a tau_proto::AgentId> {
        match recipient {
            ExternalAgentMessageRecipient::Exact(id) if id != &self.selected().target.agent => {
                Some(id)
            }
            _ => None,
        }
    }

    /// The only exact failure with a committed main receipt.
    pub(super) fn worker_fallback(&self) -> Option<&tau_proto::AgentId> {
        match self {
            Self::Connected(pin) => &pin.intended_worker,
            Self::Direct(pin) => &pin.intended_worker,
        }
        .as_ref()
        .map(|m| &m.agent)
    }

    pub(super) fn selected(&self) -> &PeerLaneSelection {
        match self {
            Self::Connected(pin) => &pin.selected,
            Self::Direct(pin) => &pin.selected,
        }
    }
}

impl Harness {
    pub(super) fn direct_author(
        &self,
        agent: &tau_proto::AgentId,
        peer: &tau_proto::SessionId,
    ) -> Option<(PeerEndpoint, u64)> {
        let owner = self.live_consent_owner(agent)?;
        if !self.exposes_peer_message(agent) || !self.unconnected_peer(peer) {
            return None;
        }
        Some((
            PeerEndpoint {
                session: self.session_runtime.current_session_id.clone(),
                main: owner.member,
            },
            owner.incarnation,
        ))
    }

    pub(super) fn unconnected_peer(&self, peer: &tau_proto::SessionId) -> bool {
        peer != &self.session_runtime.current_session_id
            && !self
                .peer_intents()
                .iter()
                .any(|c| c.local.peer.session == *peer)
            && !self
                .peer_lanes()
                .iter()
                .any(|l| l.peer == *peer && l.authority.connection().is_some())
    }
    pub(super) fn accepts_submission(
        &self,
        pin: &Submission,
        request: &ExternalAgentMessageRequest,
    ) -> bool {
        match pin {
            Submission::Connected(p) => self.accepts_peer_pin(
                p,
                &request.sender_session_id,
                &request.sender_id,
                &request.recipient_session_id,
                &request.recipient,
            ),
            Submission::Direct(p) => self.admits_direct(p, request),
        }
    }
    /// Select by actual author. A delegate replying to main cannot borrow
    /// its main's receive lane or bypass an explicit rule for the delegate.
    pub(super) fn direct_landing(
        &self,
        origin: &PeerEndpoint,
        actor: &tau_proto::channel_route::RouteMember,
    ) -> Option<PeerLaneSelection> {
        let owner = self.live_consent_owner(self.main_agent_id()?)?;
        if !self.unconnected_peer(&origin.session) {
            return None;
        }
        if let Some(lane) = self
            .peer_lanes()
            .iter()
            .find(|l| !l.outbound_denial() && l.peer == origin.session && l.actor() == &actor.agent)
        {
            if actor != &origin.main
                || lane.source() != Some(actor)
                || !matches!(&lane.authority, tau_proto::peer_lane::PeerLaneAuthority::Independent { remote_main, .. } if remote_main == actor)
            {
                return None;
            }
            return self
                .worker_lane_endpoint(lane)
                .map(|(_, selection)| selection);
        }
        Some(PeerLaneSelection {
            owner_incarnation: owner.incarnation,
            target: owner.member,
            incarnation: owner.incarnation,
            assignment: None,
            binding: *self
                .peer_messaging
                .lane_binding
                .get_or_init(tau_proto::ObservationId::random),
        })
    }

    pub(super) fn admits_direct(
        &self,
        pin: &DirectLanding,
        request: &ExternalAgentMessageRequest,
    ) -> bool {
        let participants = if let Some(worker) = &pin.worker {
            (request.recipient
                == ExternalAgentMessageRecipient::Exact(
                    pin.intended_worker
                        .as_ref()
                        .unwrap_or(&pin.selected.target)
                        .agent
                        .clone(),
                )
                || (request.recipient == ExternalAgentMessageRecipient::BareEntrypoint
                    && pin.intended_worker.is_none()
                    && pin.selected.target == pin.destination.main))
                && request.sender_id == worker.target.agent
                && worker.target.agent != pin.origin.main.agent
                && worker.assignment.is_some()
        } else {
            request.sender_id == pin.origin.main.agent
                && !matches!(&request.recipient, ExternalAgentMessageRecipient::Exact(id) if !super::peer_lane_selection::accepts_exact(&pin.selected, &pin.destination.main, id))
        };
        participants
            && request.sender_session_id == pin.origin.session
            && request.recipient_session_id == pin.destination.session
            && self.direct_still_live(pin)
    }

    pub(super) fn direct_still_live(&self, pin: &DirectLanding) -> bool {
        if self.session_runtime.current_session_id != pin.destination.session
            || !self
                .main_agent_id()
                .and_then(|id| self.live_consent_owner(id))
                .is_some_and(|o| o.member == pin.destination.main)
        {
            return false;
        }
        if let Some(worker) = &pin.intended_worker
            && (pin.worker.is_none()
                || pin.selected.target != pin.destination.main
                || pin.selected.assignment.is_some()
                || !self.current_intended_worker(worker))
        {
            return false;
        }
        let current = match &pin.worker {
            Some(worker) if pin.selected.assignment.is_some() => {
                self.worker_landing(&pin.origin, &worker.target)
            }
            Some(worker) => self.direct_landing(&pin.origin, &worker.target),
            None => self.direct_landing(&pin.origin, &pin.origin.main),
        };
        current.as_ref() == Some(&pin.selected)
    }
}
