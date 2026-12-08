//! Live receipts for publications about an existing native message.

use serde::{Deserialize, Serialize};

use super::RouteEndpoint;
use crate::{
    ConnectionId, MessageDeleted, MessageEdited, MessageFactId, MessageMoved, MessagePublisherId,
    MessageReactionAdded, MessageReactionRemoved, ObservationId, RawMessagePublisherId, SessionId,
};

/// The canonical base kind; outbound confirmations are never incoming
/// deliveries.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NativeBaseKind {
    /// Canonical input accepted by the original recipient.
    Delivered,
    /// Canonical output confirmed by the original native sender.
    Sent,
}

/// Receipt issued to one connected bridge after an exact canonical append.
/// A replayed fact or a receipt copied to another connection grants nothing.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct NativeBaseWitness {
    /// Exact original agent-journal observation.
    pub observation: ObservationId,
    /// Original accepted canonical message kind.
    pub kind: NativeBaseKind,
    /// Publisher authenticated when the base committed.
    pub publisher: MessagePublisherId,
    /// Native base identifier in that publisher's namespace.
    pub message_id: MessageFactId,
    /// Session in which the base committed.
    pub session: SessionId,
    /// Exact bridge connection owning native admission.
    pub connection: ConnectionId,
    /// Original recipient or sending actor, including its live incarnation.
    pub endpoint: RouteEndpoint,
}

/// Closed set of native observations about an already committed message.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "report", rename_all = "snake_case")]
#[expect(
    clippy::large_enum_variant,
    reason = "PublishMutation already boxes this entire report; keep one allocation for each wire variant"
)]
pub enum NativeMutation {
    /// Native replacement text.
    Edited(MessageEdited<RawMessagePublisherId>),
    /// Native deletion.
    Deleted(MessageDeleted<RawMessagePublisherId>),
    /// Native move under the bridge's visibility policy.
    Moved(MessageMoved<RawMessagePublisherId>),
    /// Positive native reaction observation.
    ReactionAdded(MessageReactionAdded<RawMessagePublisherId>),
    /// Negative native reaction observation.
    ReactionRemoved(MessageReactionRemoved<RawMessagePublisherId>),
}
