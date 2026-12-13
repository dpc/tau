//! Directed route operations for configured bridges. No operation sends user
//! content.
use serde::{Deserialize, Serialize};

use super::{NativeScope, RouteLocator, RouteMember};
use crate::{AgentId, ObservationId, SessionId};

/// Bridge-authenticated binding used for discovery and fresh native admission.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct RouteResource {
    /// Printable selector; namespace must equal the configured bridge's name.
    pub locator: RouteLocator,
    /// Verified installation and native resource, independent of the selector.
    pub scope: NativeScope,
    /// Actual ordinary receiver selected under existing native policy.
    pub ordinary: AgentId,
}

/// One directed bridge request, admitted under the current session and
/// connection.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ChannelRouteRequest {
    /// Live request correlation, 1 to 128 bytes.
    pub request_id: String,
    /// Exact attached session.
    pub session_id: SessionId,
    /// Requested operation. Replies go only to the requesting connection.
    pub operation: ChannelRouteOperation,
}

/// Opt-in private operations performed by an authenticated bridge after Ready.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ChannelRouteOperation {
    /// Transfer an existing live conversation; requires protocol 29.19.
    Handoff { request: super::HandoffRequest },
    /// Confirm the actual native message from one admitted text-send attempt,
    /// before finishing its tool call. Requires a stable native message ID.
    /// Await the publication disposition or timeout before sending `Finish`.
    PublishSent {
        /// Exact original outbound dispatch nonce.
        attempt: ObservationId,
        /// Confirmed native message, attributed to the original sending actor.
        report: Box<crate::MessageSent<crate::RawMessagePublisherId>>,
    },
    /// Publish to the base's original recipient after native admission.
    PublishMutation {
        /// Live base owned by this connection.
        base: Box<super::NativeBaseWitness>,
        /// Exact native observation; the harness stamps the publisher.
        report: Box<super::NativeMutation>,
    },
    /// Release an original receipt when the native adapter retires its base.
    RetireBase {
        /// Exact receipt; cannot retire a replacement.
        base: Box<super::NativeBaseWitness>,
    },
    /// Admit an actual native create after bridge policy checks (29.38).
    /// A denial counts as one attempt. On Reconciled, publish the pinned
    /// report exactly as for Reconcile.
    Admit {
        /// Native binding and ordinary recipient before local routing.
        resource: RouteResource,
        /// Publisher-wide occurrence and immutable evidence.
        occurrence: super::NativeOccurrence,
        /// Independent evidence required to admit a new occurrence.
        intent: super::ReconciliationIntent,
    },
    /// Resolve or reserve one exact native occurrence under the current
    /// binding.
    Reconcile {
        /// Resource authorized by the native bridge.
        resource: RouteResource,
        /// Identity and immutable content evidence, independent of delivery
        /// attempt.
        occurrence: super::NativeOccurrence,
        /// Independent evidence for selecting a first recipient on a miss.
        intent: super::ReconciliationIntent,
    },
    /// Volatile native dispatch operations, gated on protocol 29.14.
    Outbound {
        /// Bridge-owned request, sent only on its configured connection.
        request: super::OutboundRequest,
    },
    /// Advertise a resource currently controlled by the canonical session main.
    Advertise {
        /// Verified binding.
        resource: RouteResource,
    },
    /// Remove discovery for this exact binding; never clear durable policy.
    Withdraw {
        /// Previously advertised binding; stale withdrawal cannot remove a
        /// replacement.
        resource: RouteResource,
    },
    /// Select a recipient for newly admitted input; this is not an acceptance
    /// or retry lookup.
    SelectFresh {
        /// Current binding revalidated by the native adapter.
        resource: RouteResource,
    },
}

/// Exact recipient snapshot; the generation belongs to the currently loaded
/// worker.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct RouteEndpoint {
    /// Echo this optional resource fingerprint on ordinary pinned delivery.
    /// Only local handoff uses it; it grants no endpoint or send authority.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub route_origin: Option<Box<[u8; 32]>>,
    /// Unique to one harness session binding; run-local generation numbers
    /// cannot cross restarts.
    pub binding: ObservationId,
    /// Durable agent and journal identity.
    pub member: RouteMember,
    /// Current process-local loaded agent generation.
    pub loaded_generation: u64,
}

/// A selection has no send authority by itself and must never be replayed.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ChannelRouteOutcome {
    /// Terminal local policy refusal. Native responses are up to the bridge.
    Denied,
    /// Canonical publication succeeded on the original endpoint.
    Published {
        /// Newly appended observation, distinct from its base.
        observation: ObservationId,
        /// Only a base publication can issue a new live receipt.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        witness: Option<Box<super::NativeBaseWitness>>,
    },
    /// Original owner, subject to native policy and final canonical
    /// verification.
    Reconciled {
        /// Live recipient required for accounting and confirmation.
        endpoint: RouteEndpoint,
        /// Connection to use for the subsequent pinned acceptance.
        connection: crate::ConnectionId,
        /// Request-bound selection or retained fact; lookup alone never
        /// accepts.
        owner: super::ReconciledOwner,
    },
    /// Exact resource address and a run-local handle for its offer incarnation.
    Offered {
        /// Pass this exact address to `message` or `channel_action`.
        address: String,
        /// Exact handle used for retire; never reused for a replacement offer.
        handle: ObservationId,
    },
    /// Advertisement or withdrawal completed.
    Updated,
    /// No matched assignment: ordinary native semantics apply.
    Ordinary {
        /// Current bridge connection fencing a subsequent pinned acceptance.
        connection: crate::ConnectionId,
        /// Exact ordinary receiver.
        endpoint: RouteEndpoint,
    },
    /// Most-specific policy selected an exact live target.
    Assigned {
        /// Current bridge connection fencing a subsequent pinned acceptance.
        connection: crate::ConnectionId,
        /// Main whose native capability is delegated.
        issuer: RouteEndpoint,
        /// Exact selected target.
        target: RouteEndpoint,
        /// Exact policy generation; not a bearer grant.
        generation: ObservationId,
    },
    /// A matching assignment is inactive. Never fall back to the ordinary
    /// receiver.
    Inactive,
    /// Selection could not establish authoritative state; preserve native retry
    /// behavior.
    Unknown,
    /// Operation was refused without changing policy.
    Rejected {
        /// Content-free reason.
        reason: String,
    },
}

/// Directed result for one bridge RPC, not a journal or message fact.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ChannelRouteResult {
    /// Correlation from the request.
    pub request_id: String,
    /// Selected recipient or control outcome.
    pub outcome: ChannelRouteOutcome,
}

/// Submit to the recipient selected at native admission, without looking up the
/// route again.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PinnedMessageAcceptance {
    /// Required for a reconciliation selection; absent on legacy submissions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reconciliation: Option<super::ReconciliationPin>,
    /// Correlated acceptance under the existing duplicate and publication
    /// semantics.
    pub request: crate::MessageAcceptanceRequest,
    /// Exact loaded recipient from the original selection.
    pub endpoint: RouteEndpoint,
    /// Live bridge connection on which the selection was made.
    pub connection: crate::ConnectionId,
}
