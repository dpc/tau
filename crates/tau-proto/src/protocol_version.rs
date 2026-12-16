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
    /// Both inter-harness peers must authenticate probes and enforce ordered
    /// grants.
    pub const fn supports_directional_peers(self) -> bool {
        self.major == 29 && self.minor >= 53
    }

    /// Whether the UI renders assistant text attached to a tool result.
    pub const fn supports_conversation_text(self) -> bool {
        self.major == 29 && self.minor >= 50
    }

    /// Whether a subscriber can decode a harness-accepted exec answer.
    pub const fn supports_exec_final(self) -> bool {
        self.major == 29 && self.minor >= 49
    }

    /// Whether the harness selects the terminal view from a dual report.
    pub const fn supports_tool_views(self) -> bool {
        self.major == 29 && self.minor >= 44
    }

    /// Whether ordinary registered functions support automatic exec signatures.
    pub const fn supports_automatic_exec(self) -> bool {
        self.major == 29 && self.minor >= 43
    }

    /// Whether a subscriber can decode session-wide peer rules.
    pub const fn supports_peer_prefixes(self) -> bool {
        self.major == 29 && self.minor >= 40
    }

    /// Whether an exact worker send can fall back to the receiving main.
    pub const fn supports_worker_fallback(self) -> bool {
        self.major == 29 && self.minor >= 36
    }

    /// Whether either main can delegate an existing direct conversation.
    pub const fn supports_peer_main_delegation(self) -> bool {
        self.major == 29 && self.minor >= 35
    }

    /// Whether an exact peer address can land on an unassigned receiving main.
    pub const fn supports_unassigned_main_delivery(self) -> bool {
        self.major == 29 && self.minor >= 30
    }

    /// Whether an authorized actor may address an exact sender resource by
    /// locator.
    pub const fn supports_sender_resources(self) -> bool {
        self.major == 29 && self.minor >= 29
    }

    /// Whether the harness can decode a private WebSocket request difference.
    pub const fn supports_websocket_request_difference(self) -> bool {
        self.major == 29 && self.minor >= 26
    }

    /// Whether both mains can coordinate a worker request without forwarding
    /// its body.
    pub const fn supports_route_requests(self) -> bool {
        self.major == 29 && self.minor >= 24
    }

    /// Whether a bridge may expose proactive message offers by locator.
    pub const fn supports_requestable_offers(self) -> bool {
        self.major == 29 && self.minor >= 23
    }

    /// Whether exact workers can communicate using just reciprocal local
    /// assignments.
    pub const fn supports_worker_routes(self) -> bool {
        self.major == 29 && self.minor >= 22
    }

    /// Whether a subscriber understands pull-only worker assignment receipts.
    pub const fn supports_route_notices(self) -> bool {
        self.major == 29 && self.minor >= 21
    }

    /// Whether admitted peers can submit a bare message between their live
    /// mains.
    pub const fn supports_direct_peer_messages(self) -> bool {
        self.major == 29 && self.minor >= 20
    }

    /// Whether both sides can transfer an existing native conversation.
    pub const fn supports_live_handoff(self) -> bool {
        self.major == 29 && self.minor >= 19
    }
    /// Whether ordinary peer messages require bilateral consent and
    /// receiver-owned selection.
    pub const fn supports_connected_messages(self) -> bool {
        self.major == 29 && self.minor >= 18
    }

    /// Whether this exact major can exchange connected peer consent decisions.
    pub const fn supports_peer_consent(self) -> bool {
        self.major == 29 && self.minor >= 17
    }

    /// Whether a native bridge can publish facts about an original live base.
    pub const fn supports_directed_message_facts(self) -> bool {
        self.major == 29 && self.minor >= 16
    }
    /// Whether a subscriber understands inbound denial assignments.
    pub const fn supports_native_denials(self) -> bool {
        self.major == 29 && self.minor >= 38
    }
    /// Whether bridges can request native admission with explicit denial.
    pub const fn supports_native_admission(self) -> bool {
        self.major == 29 && self.minor >= 42
    }
    /// Whether both sides can arbitrate a stable native occurrence.
    pub const fn supports_native_reconciliation(self) -> bool {
        self.major == 29 && self.minor >= 42
    }
    /// Whether the connection understands private, actor-attributed native
    /// dispatch.
    pub const fn supports_outbound_dispatch(self) -> bool {
        self.major == 29 && self.minor >= 14
    }

    /// Whether this peer understands opt-in channel route RPCs and session
    /// policy facts.
    pub const fn supports_channel_routes(self) -> bool {
        self.major == 29 && 13 <= self.minor
    }

    /// Whether configured action owners may return an unpublished terminal
    /// result.
    pub const fn supports_private_action_results(self) -> bool {
        self.major == 29 && self.minor >= 12
    }

    /// Whether a peer can exchange typed external message moves.
    pub const fn supports_message_moves(self) -> bool {
        self.major == 29 && self.minor >= 10
    }

    /// Whether the host supports direct message backings and read-only hints.
    pub const fn supports_direct_message_backing(self) -> bool {
        self.major == 29 && self.minor >= 56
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
