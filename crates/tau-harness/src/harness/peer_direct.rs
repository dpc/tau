//! One-shot delivery to an existing main. The recipient's probe observation
//! pins an eligible landing; only a body-bound callback authorizes a receive.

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

    fn unconnected_peer(&self, peer: &tau_proto::SessionId) -> bool {
        peer != &self.session_runtime.current_session_id
            && !self
                .peer_intents()
                .iter()
                .any(|c| c.local.peer.session == *peer)
            && !self.peer_lanes().iter().any(|l| l.peer == *peer)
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
    /// Observe the loaded canonical main only when no assigned or connected
    /// lane takes precedence. An old acceptance never becomes a direct grant.
    pub(super) fn direct_landing(&self, origin: &PeerEndpoint) -> Option<DirectLanding> {
        let owner = self.live_consent_owner(self.main_agent_id()?)?;
        if !self.unconnected_peer(&origin.session) {
            return None;
        }
        Some(DirectLanding {
            origin: origin.clone(),
            destination: PeerEndpoint {
                session: self.session_runtime.current_session_id.clone(),
                main: owner.member.clone(),
            },
            selected: PeerLaneSelection {
                owner_incarnation: owner.incarnation,
                target: owner.member,
                incarnation: owner.incarnation,
                assignment: None,
                binding: *self
                    .peer_messaging
                    .lane_binding
                    .get_or_init(tau_proto::ObservationId::random),
            },
        })
    }

    pub(super) fn admits_direct(
        &self,
        pin: &DirectLanding,
        request: &ExternalAgentMessageRequest,
    ) -> bool {
        request.recipient == ExternalAgentMessageRecipient::BareEntrypoint
            && request.sender_id == pin.origin.main.agent
            && request.sender_session_id == pin.origin.session
            && request.recipient_session_id == pin.destination.session
            && self.direct_still_live(pin)
    }

    pub(super) fn direct_still_live(&self, pin: &DirectLanding) -> bool {
        self.direct_landing(&pin.origin).as_ref() == Some(pin)
    }
}
