//! Read-only identities for incoming messages still owned by the scheduler.

use serde::{Deserialize, Serialize};

use crate::{AgentMessageId, Event, MessageFactId, MessagePublisherId};

/// Identity of an incoming transcript message awaiting scheduler consumption.
///
/// This is presentation state, not activation authority or a delivery receipt.
/// External mutations have no independent message identity and are not
/// included.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum QueuedContextItem {
    /// Incoming external base message, scoped to its configured publisher.
    ExternalMessage {
        /// Authenticated publisher namespace.
        publisher: MessagePublisherId,
        /// Publisher-scoped base-message identifier.
        message_id: MessageFactId,
    },
    /// Incoming inter-agent message.
    AgentMessage {
        /// Stable logical message identity shared with its sender projection.
        message_id: AgentMessageId,
    },
}

impl QueuedContextItem {
    /// Extracts an incoming message identity without asserting that it is
    /// queued.
    pub fn from_event(event: &Event) -> Option<Self> {
        match event {
            Event::MessageDelivered(message) => Some(Self::ExternalMessage {
                publisher: message.publisher_extension_id.clone(),
                message_id: message.message_id.clone(),
            }),
            Event::AgentMessageReceived(message) => Some(Self::AgentMessage {
                message_id: message.message_id.clone(),
            }),
            _ => None,
        }
    }
}
