use std::fmt;

use serde::{Deserialize, Serialize};

/// Harness-peer wire and extension-visible event contract revision.
///
/// `SPEC-extension-protocol-versioning` defines the major/minor policy.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
pub struct ProtocolVersion {
    /// Compatibility generation, advanced for changes whose mixed versions
    /// cannot operate even in a workable degraded state.
    pub major: u32,
    /// Best-effort revision. Different values within one generation permit
    /// some workable degraded operation.
    pub minor: u32,
}

impl ProtocolVersion {
    // Keep historical thresholds for best-effort decoding. These checks
    // describe individual wire shapes, not connection admission.
    pub(crate) const fn supports_since_29(self, minor: u32) -> bool {
        self.major == 30 || (self.major == 29 && self.minor >= minor)
    }

    /// Whether a subscriber understands agent attention requests.
    pub const fn supports_attention_requests(self) -> bool {
        self.supports_since_29(2)
    }

    /// Whether the harness accepts a split conversational turn.
    pub const fn supports_captured_turns(self) -> bool {
        self.supports_since_29(9)
    }

    /// Whether the harness accepts audio on internal Data prompts.
    pub const fn supports_prompt_audio(self) -> bool {
        self.supports_since_29(60)
    }

    /// Whether a tool start carries the ordering phase.
    pub const fn supports_ordered_starts(self) -> bool {
        self.supports_since_29(34)
    }

    /// Whether the provider understands images on background results.
    pub const fn supports_background_images(self) -> bool {
        self.supports_since_29(46)
    }

    /// Both inter-harness peers must authenticate probes and enforce ordered
    /// grants.
    pub const fn supports_directional_peers(self) -> bool {
        self.major == crate::PROTOCOL_VERSION.major
    }

    /// Whether the UI renders assistant text attached to a tool result.
    pub const fn supports_conversation_text(self) -> bool {
        self.supports_since_29(50)
    }

    /// Whether a subscriber can decode a harness-accepted exec answer.
    pub const fn supports_exec_final(self) -> bool {
        self.supports_since_29(49)
    }

    /// Whether the harness selects the terminal view from a dual report.
    pub const fn supports_tool_views(self) -> bool {
        self.supports_since_29(44)
    }

    /// Whether ordinary registered functions support automatic exec signatures.
    pub const fn supports_automatic_exec(self) -> bool {
        self.supports_since_29(43)
    }

    /// Whether a subscriber can decode session-wide peer rules.
    pub const fn supports_peer_prefixes(self) -> bool {
        self.supports_since_29(40)
    }

    /// Whether an exact worker send can fall back to the receiving main.
    pub const fn supports_worker_fallback(self) -> bool {
        self.supports_since_29(36)
    }

    /// Whether either main can delegate an existing direct conversation.
    pub const fn supports_peer_main_delegation(self) -> bool {
        self.supports_since_29(35)
    }

    /// Whether an exact peer address can land on an unassigned receiving main.
    pub const fn supports_unassigned_main_delivery(self) -> bool {
        self.supports_since_29(30)
    }

    /// Whether an authorized actor may address an exact sender resource by
    /// locator.
    pub const fn supports_sender_resources(self) -> bool {
        self.supports_since_29(29)
    }

    /// Whether the harness can decode a private WebSocket request difference.
    pub const fn supports_websocket_request_difference(self) -> bool {
        self.supports_since_29(26)
    }

    /// Whether both mains can coordinate a worker request without forwarding
    /// its body.
    pub const fn supports_route_requests(self) -> bool {
        self.supports_since_29(24)
    }

    /// Whether a bridge may expose proactive message offers by locator.
    pub const fn supports_requestable_offers(self) -> bool {
        self.supports_since_29(23)
    }

    /// Whether exact workers can communicate using just reciprocal local
    /// assignments.
    pub const fn supports_worker_routes(self) -> bool {
        self.supports_since_29(22)
    }

    /// Whether a subscriber understands pull-only worker assignment receipts.
    pub const fn supports_route_notices(self) -> bool {
        self.supports_since_29(21)
    }

    /// Whether admitted peers can submit a bare message between their live
    /// mains.
    pub const fn supports_direct_peer_messages(self) -> bool {
        self.supports_since_29(20)
    }

    /// Whether both sides can transfer an existing native conversation.
    pub const fn supports_live_handoff(self) -> bool {
        self.supports_since_29(19)
    }
    /// Whether ordinary peer messages require bilateral consent and
    /// receiver-owned selection.
    pub const fn supports_connected_messages(self) -> bool {
        self.supports_since_29(18)
    }

    /// Whether this exact major can exchange connected peer consent decisions.
    pub const fn supports_peer_consent(self) -> bool {
        self.supports_since_29(17)
    }

    /// Whether a native bridge can publish facts about an original live base.
    pub const fn supports_directed_message_facts(self) -> bool {
        self.supports_since_29(16)
    }
    /// Whether a subscriber understands inbound denial assignments.
    pub const fn supports_native_denials(self) -> bool {
        self.supports_since_29(38)
    }
    /// Whether bridges can request native admission with explicit denial.
    pub const fn supports_native_admission(self) -> bool {
        self.supports_since_29(42)
    }
    /// Whether both sides can arbitrate a stable native occurrence.
    pub const fn supports_native_reconciliation(self) -> bool {
        self.supports_since_29(42)
    }
    /// Whether the connection understands private, actor-attributed native
    /// dispatch.
    pub const fn supports_outbound_dispatch(self) -> bool {
        self.supports_since_29(14)
    }

    /// Whether this peer understands opt-in channel route RPCs and session
    /// policy facts.
    pub const fn supports_channel_routes(self) -> bool {
        self.supports_since_29(13)
    }

    /// Whether configured action owners may return an unpublished terminal
    /// result.
    pub const fn supports_private_action_results(self) -> bool {
        self.supports_since_29(12)
    }

    /// Whether a peer can exchange typed external message moves.
    pub const fn supports_message_moves(self) -> bool {
        self.supports_since_29(10)
    }

    /// Whether the host supports direct message backings and read-only hints.
    pub const fn supports_direct_message_backing(self) -> bool {
        self.supports_since_29(56)
    }

    /// Creates an explicit protocol revision.
    pub const fn new(major: u32, minor: u32) -> Self {
        Self { major, minor }
    }
}

impl fmt::Display for ProtocolVersion {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}.{}", self.major, self.minor)
    }
}
