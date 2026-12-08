use serde::{Deserialize, Serialize};

use crate::{
    ContextAttributes, MessageConversation, MessageLinks, MessageMentionEvidence, MessageParty,
    MessageReplyContext,
};

mod metadata;
mod wire;

use metadata::MessageMetadata;

mod delivery;
mod rendering;
#[cfg(test)]
mod tests;

/// Participant-authored content, separate from authenticated delivery identity.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(from = "wire::MessageWire", into = "wire::MessageWire")]
pub struct ContextMessage {
    /// Plain participant text without outer framing.
    body: String,
    /// Allocate optional rich fields together, leaving ordinary body-only
    /// messages small in transcript and pending-delivery enums.
    metadata: Option<Box<MessageMetadata>>,
}

impl ContextMessage {
    /// Start a message with no optional content metadata.
    #[must_use]
    pub fn builder(body: impl Into<String>) -> Self {
        Self {
            body: body.into(),
            ..Self::default()
        }
    }

    /// Attach a descriptive source distinct from authenticated sender or native
    /// reply target.
    #[must_use]
    pub fn source_locator(mut self, source: crate::channel_route::RouteLocator) -> Self {
        self.metadata_mut().source_locator = Some(source);
        self
    }

    /// Describe the external participant without asserting core-agent identity.
    #[must_use]
    pub fn sender(mut self, sender: MessageParty) -> Self {
        self.metadata_mut().sender = Some(sender);
        self
    }

    /// Attach native conversation metadata.
    #[must_use]
    pub fn conversation(mut self, conversation: MessageConversation) -> Self {
        self.metadata_mut().conversation = Some(conversation);
        self
    }

    /// Attach native message relationships without granting routing authority.
    #[must_use]
    pub fn links(mut self, links: MessageLinks) -> Self {
        if links != MessageLinks::default() || self.metadata.is_some() {
            self.metadata_mut().links = links;
        }
        if self.is_plain_text() {
            self.metadata = None;
        }
        self
    }

    /// Attach a frozen parent quote and reference.
    #[must_use]
    pub fn reply_context(mut self, reply_context: MessageReplyContext) -> Self {
        self.metadata_mut().reply_context = Some(reply_context);
        self
    }

    /// Attach body-bound mention evidence.
    #[must_use]
    pub fn mentions(mut self, mentions: MessageMentionEvidence) -> Self {
        self.metadata_mut().mentions = Some(mentions);
        self
    }

    /// Add a nonstandard presentation attribute, rejecting collisions.
    pub fn custom_attribute(
        mut self,
        name: impl Into<String>,
        value: impl Into<String>,
    ) -> Result<Self, String> {
        self.metadata_mut().attributes.insert(name, value)?;
        Ok(self)
    }

    /// Finish construction; delivery paths retain their domain-specific limits.
    pub fn build(mut self) -> Result<Self, String> {
        if self.is_plain_text() {
            self.metadata = None;
        }
        Ok(self)
    }

    /// Borrow the plain participant body.
    #[must_use]
    pub fn body(&self) -> &str {
        &self.body
    }

    /// Borrow the optional external participant.
    #[must_use]
    pub fn external_sender(&self) -> Option<&MessageParty> {
        self.metadata().sender.as_ref()
    }

    /// Borrow native conversation metadata.
    #[must_use]
    pub fn message_conversation(&self) -> Option<&MessageConversation> {
        self.metadata().conversation.as_ref()
    }

    /// Borrow descriptive native relationships.
    #[must_use]
    pub fn message_links(&self) -> &MessageLinks {
        &self.metadata().links
    }

    /// Borrow the frozen parent context.
    #[must_use]
    pub fn message_reply_context(&self) -> Option<&MessageReplyContext> {
        self.metadata().reply_context.as_ref()
    }

    /// Borrow body-bound mention evidence.
    #[must_use]
    pub fn mention_evidence(&self) -> Option<&MessageMentionEvidence> {
        self.metadata().mentions.as_ref()
    }

    /// Borrow nonstandard presentation attributes.
    #[must_use]
    pub fn custom_attributes(&self) -> &ContextAttributes {
        &self.metadata().attributes
    }

    /// Whether this message carries only plain body text.
    #[must_use]
    pub fn is_plain_text(&self) -> bool {
        self.metadata
            .as_ref()
            .is_none_or(|metadata| metadata.is_empty())
    }

    /// Account for all content in admission budgets, preserving text-only
    /// limits.
    ///
    /// Rich content counts its complete JSON representation so optional fields
    /// cannot bypass a delivery's existing byte budget.
    #[must_use]
    pub fn content_bytes(&self) -> usize {
        if self.is_plain_text() {
            self.body.len()
        } else {
            serde_json::to_vec(self)
                .expect("message content is JSON-serializable")
                .len()
        }
    }
}

impl From<String> for ContextMessage {
    fn from(body: String) -> Self {
        Self::builder(body)
    }
}

impl From<&str> for ContextMessage {
    fn from(body: &str) -> Self {
        Self::builder(body)
    }
}
