use std::sync::LazyLock;

use super::*;

/// Optional participant content, allocated only when a producer supplies it.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub(super) struct MessageMetadata {
    /// Display locator; the authenticated publisher checks the instance at
    /// admission.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) source_locator: Option<crate::channel_route::RouteLocator>,
    /// External participant, never authenticated core-agent identity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) sender: Option<MessageParty>,
    /// Native conversation description.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) conversation: Option<MessageConversation>,
    /// Descriptive native relationships, not reply capabilities.
    #[serde(default)]
    pub(super) links: MessageLinks,
    /// Frozen native parent context.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) reply_context: Option<MessageReplyContext>,
    /// Evidence tied to the exact body.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) mentions: Option<MessageMentionEvidence>,
    /// Nonstandard presentation metadata.
    #[serde(default, skip_serializing_if = "ContextAttributes::is_empty")]
    pub(super) attributes: ContextAttributes,
}

impl MessageMetadata {
    pub(super) fn is_empty(&self) -> bool {
        self.source_locator.is_none()
            && self.sender.is_none()
            && self.conversation.is_none()
            && self.links == MessageLinks::default()
            && self.reply_context.is_none()
            && self.mentions.is_none()
            && self.attributes.is_empty()
    }
}

impl ContextMessage {
    /// Borrow a shared empty value without allocating for plain text.
    pub(super) fn metadata(&self) -> &MessageMetadata {
        static EMPTY: LazyLock<MessageMetadata> = LazyLock::new(MessageMetadata::default);
        self.metadata.as_deref().unwrap_or(&EMPTY)
    }

    /// Allocate the optional fields together on first use.
    pub(super) fn metadata_mut(&mut self) -> &mut MessageMetadata {
        self.metadata.get_or_insert_with(Box::default)
    }
}
