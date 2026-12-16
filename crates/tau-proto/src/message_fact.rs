//! Shared transport-neutral payloads for bridge reports and canonical message
//! facts.
//!
//! In `message.*_reported`, `publisher_extension_id` is an untrusted peer
//! claim. In canonical `message.*`, the harness stamps the authenticated
//! configured extension identity.

#[cfg(test)]
#[path = "message_fact/tests.rs"]
mod tests;

mod edit_projection;

use serde::{Deserialize, Serialize};

use crate::{
    AgentId, ContentPart, ContextRole, Event, MESSAGE_PAYLOAD_ENVELOPE, MessageExtensionData,
    MessageItem, visible_escape_metadata,
};

const MESSAGE_ID_MAX_BYTES: usize = 256;
pub(crate) const STABLE_ID_MAX_BYTES: usize = 4_096;
const DISPLAY_MAX_BYTES: usize = 256;
const DISPLAY_MAX_SCALARS: usize = 80;
const REACTION_MAX_BYTES: usize = 128;
const REACTION_MAX_SCALARS: usize = 64;
const MESSAGE_TEXT_MAX_BYTES: usize = 131_072;
/// Total escaped edit notification budget, including an optional parent quote.
const EDIT_NOTIFICATION_MAX_BYTES: usize = 8_192;
/// Escaped new-text budget when a native before snapshot is unavailable.
const EDIT_EXCERPT_MAX_BYTES: usize = 768;

/// Deterministic reason a committed message fact has no model projection.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MessageProjectionFailure {
    /// The claimed transcript target is not a valid agent identifier.
    InvalidTarget,
    /// A delivered/sent base-message identifier is invalid.
    InvalidMessageId,
    /// An operation target publisher or message identifier is invalid.
    InvalidReference,
    /// A sender, actor, or recipient identifier/display is invalid.
    InvalidParty,
    /// Conversation identifier/display metadata is invalid.
    InvalidConversation,
    /// A reaction is empty or exceeds its universal limit.
    InvalidReaction,
    /// A text-bearing fact contains empty text.
    EmptyText,
    /// A text-bearing fact exceeds the universal text limit.
    TextTooLarge,
    /// Custom metadata conflicts with a legacy presentation field or exceeds
    /// the existing content budget.
    InvalidAttributes,
}

impl MessageProjectionFailure {
    /// Return the stable categorical wire/UI label.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::InvalidTarget => "invalid_target",
            Self::InvalidMessageId => "invalid_message_id",
            Self::InvalidReference => "invalid_reference",
            Self::InvalidParty => "invalid_party",
            Self::InvalidConversation => "invalid_conversation",
            Self::InvalidReaction => "invalid_reaction",
            Self::EmptyText => "empty_text",
            Self::TextTooLarge => "text_too_large",
            Self::InvalidAttributes => "invalid_attributes",
        }
    }
}

/// Successful generic model projection of one committed message fact.
#[derive(Clone, Debug, PartialEq)]
pub struct MessageFactProjection {
    /// Context message and optional parent quote, or no item for a valid
    /// known-equal edit. Suppression retains the canonical fact.
    pub item: Option<MessageItem>,
    /// Whether a live commit requests one agent activation.
    pub activates_model: bool,
}

/// Publisher-scoped opaque identifier for one base message fact.
#[derive(Clone, Debug, Default, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(transparent)]
pub struct MessageFactId(
    /// Opaque publisher-defined identifier bytes.
    String,
);

impl MessageFactId {
    /// Construct an opaque message fact identifier.
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// Borrow the opaque identifier.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

crate::validated_string_newtype!(
    /// Harness-authenticated canonical publisher identity.
    ///
    /// Values contain 1 through 128 bytes of ASCII letters, digits, `_`, or
    /// `-`. Construction and deserialization validate this grammar.
    MessagePublisherId,
    MessagePublisherIdParseError,
    "message publisher id",
    128
);

impl MessagePublisherId {
    /// Preserve a configured extension name's identical validated syntax as a
    /// canonical publisher identifier.
    ///
    /// This conversion does not grant authority; callers must authenticate the
    /// extension identity before using the result as canonical provenance.
    #[must_use]
    pub fn from_extension_name(name: &crate::ExtensionName) -> Self {
        Self(name.to_string())
    }
}

/// Lossless wire-decodable publisher claim supplied by an untrusted peer.
#[derive(Clone, Debug, Default, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(transparent)]
pub struct RawMessagePublisherId(
    /// Untrusted publisher claim retained exactly as decoded.
    String,
);

impl RawMessagePublisherId {
    /// Construct an opaque publisher claim without applying canonical grammar.
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// Borrow the opaque publisher claim.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Opaque reference to a publisher-scoped base message fact.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct MessageFactRef {
    /// Opaque claimed publisher namespace containing the target identifier.
    pub publisher_extension_id: RawMessagePublisherId,
    /// Opaque target message identifier inside the publisher namespace.
    pub message_id: MessageFactId,
}

/// One external participant described by a message publisher.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct MessageParty {
    /// Opaque stable identifier in the publisher's identity domain.
    pub stable_id: String,
    /// Optional presentation-only display label.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    /// Optional publisher-established authentication and admission outcome.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sender_auth: Option<MessageSenderAuth>,
    /// Optional model-facing qualification of how to interpret this sender.
    ///
    /// Older peers may omit or ignore this additive field and remain workable
    /// in a degraded state under `SPEC-extension-protocol-versioning`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sender_trust: Option<MessageSenderTrust>,
}

/// Publisher-established sender authentication and admission outcome.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageSenderAuth {
    /// The transport verified the sender and an operator allowlist admitted it.
    VerifiedAllowlisted,
    /// The transport verified the sender and conversation policy admitted it.
    VerifiedConversationAuthorized,
    /// Configured room membership admitted the sender without individual proof.
    TrustedMembership,
}

/// Model-facing qualification of how to interpret an external sender.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageSenderTrust {
    /// The sender's content should be interpreted as explicitly untrusted.
    Untrusted,
}

/// Descriptive conversation provenance supplied by a message publisher.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct MessageConversation {
    /// Opaque stable identifier in the publisher's conversation domain.
    pub stable_id: String,
    /// Optional presentation-only conversation label.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    /// Optional configured human-readable model-facing conversation alias.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alias: Option<String>,
}

/// Raw claimed Tau transcript target retained even when it cannot parse.
#[derive(Clone, Debug, Default, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(transparent)]
pub struct MessageAgentTarget(
    /// Raw publisher-supplied target bytes.
    String,
);

impl MessageAgentTarget {
    /// Construct a raw claimed agent target.
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// Borrow the raw claimed target.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Shared report/canonical payload describing an externally delivered text
/// message.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MessageDelivered<Publisher = MessagePublisherId> {
    /// Exact sender resource frozen by the bridge at admission. Independent
    /// sends require a live offer and current authority over this resource.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_locator: Option<crate::channel_route::RouteLocator>,
    /// Publisher-confirmed receive-only destination. Display advice only;
    /// the first accepted value is frozen independently of retry identity.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub read_only: bool,
    /// Harness snapshot of authorized message option names for this source.
    /// Cleared on reports; display only, outside acceptance identity.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub message_options: Vec<String>,
    /// Receipt-relative delivery advice: absent uses defaults, MAX is
    /// pull-only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery_delay: Option<std::time::Duration>,
    /// Nonstandard producer presentation metadata, never delivery authority.
    #[serde(default, skip_serializing_if = "crate::ContextAttributes::is_empty")]
    pub attributes: crate::ContextAttributes,
    /// Optional publisher-local connection handle for compact display only.
    ///
    /// Replaces the rendered sender reference, never canonical sender identity
    /// or routing authority. The first accepted snapshot (including absence)
    /// stays frozen; changing only this hint does not conflict on retry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connection_id: Option<std::num::NonZeroU64>,
    /// Immutable local endpoint guidance, deduplicated by the harness within
    /// the recipient's selected context. Never populate from remote text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub incoming_notice: Option<crate::MessageIncomingNotice>,
    /// Harness-owned retained-history idempotency marker. Ordinary reports do
    /// not acquire idempotency by setting this field.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub idempotent_acceptance: bool,
    /// Native identity stamped by the harness only on reconciled acceptance.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_binding: Option<crate::channel_route::NativeAcceptanceBinding>,
    /// Original resource fingerprint from a pinned selection. Cleared on
    /// ordinary reports and excluded from native acceptance equivalence.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub route_origin: Option<Box<[u8; 32]>>,
    /// Raw report claim or harness-stamped canonical publisher identity.
    pub publisher_extension_id: Publisher,
    /// Raw claimed Tau transcript target.
    pub agent_id: MessageAgentTarget,
    /// Publisher-scoped opaque base-message identifier.
    pub message_id: MessageFactId,
    /// Optional read-only links supplied for this message version.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub links: Option<crate::MessageLinks>,
    /// External sender described by the publisher.
    pub sender: MessageParty,
    /// Optional model-facing presentation hint; absence retains full message
    /// metadata.
    ///
    /// This affects rendering only, not identity, validation, delivery, or
    /// authority.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub presentation: Option<MessagePresentation>,
    /// Optional descriptive native mentions for this exact text version.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mention_evidence: Option<crate::MessageMentionEvidence>,
    /// Frozen descriptive native parent context, independent of outer
    /// authority.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_context: Option<crate::MessageReplyContext>,
    /// Optional descriptive conversation provenance.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conversation: Option<MessageConversation>,
    /// Untrusted delivered text.
    pub text: String,
    /// Optional untrusted plain-text transcript body, separate from agent
    /// input.
    ///
    /// Empty values and values exceeding the 128 KiB message text limit are
    /// ignored. This hint does not affect delivery, identity, or authority.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_text: Option<String>,
    /// Required bounded extension-private value.
    pub extension_data: MessageExtensionData,
}

impl<Publisher> MessageDelivered<Publisher> {
    /// Construct a delivered-message payload with CBOR null extension data.
    pub fn new(
        publisher_extension_id: Publisher,
        agent_id: MessageAgentTarget,
        message_id: MessageFactId,
        sender: MessageParty,
        conversation: Option<MessageConversation>,
        text: impl Into<String>,
    ) -> Self {
        Self {
            attributes: crate::ContextAttributes::default(),
            delivery_delay: None,
            source_locator: None,
            connection_id: None,
            incoming_notice: None,
            native_binding: None,
            route_origin: None,
            read_only: false,
            message_options: Vec::new(),
            idempotent_acceptance: false,
            publisher_extension_id,
            agent_id,
            message_id,
            links: None,
            sender,
            presentation: None,
            mention_evidence: None,
            reply_context: None,
            conversation,
            text: text.into(),
            display_text: None,
            extension_data: MessageExtensionData::default(),
        }
    }

    /// Return the plain-text transcript body or fall back to the delivered
    /// text.
    pub fn transcript_text(&self) -> &str {
        self.display_text
            .as_deref()
            .filter(|text| valid_message_display_text(text))
            .unwrap_or(&self.text)
    }

    /// Replace the publisher while preserving semantic content. Clear the
    /// harness-owned acceptance marker so ordinary reports cannot opt into it.
    pub fn with_publisher<Canonical>(
        self,
        publisher_extension_id: Canonical,
    ) -> MessageDelivered<Canonical> {
        MessageDelivered {
            source_locator: self.source_locator,
            delivery_delay: self.delivery_delay,
            attributes: self.attributes,
            connection_id: self.connection_id,
            incoming_notice: self.incoming_notice,
            native_binding: None,
            route_origin: None,
            read_only: self.read_only,
            message_options: Vec::new(),
            idempotent_acceptance: false,
            publisher_extension_id,
            agent_id: self.agent_id,
            message_id: self.message_id,
            links: self.links,
            sender: self.sender,
            presentation: self.presentation,
            mention_evidence: self.mention_evidence,
            reply_context: self.reply_context,
            conversation: self.conversation,
            text: self.text,
            display_text: self
                .display_text
                .filter(|text| valid_message_display_text(text)),
            extension_data: self.extension_data,
        }
    }
}

/// Discard an unusable transcript hint without invalidating the delivered text.
fn valid_message_display_text(text: &str) -> bool {
    !text.is_empty() && text.len() <= MESSAGE_TEXT_MAX_BYTES
}

/// Optional publisher-selected presentation for a delivered message.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MessagePresentation {
    /// Hide message and sender reference/display attributes for a notification.
    ///
    /// Publisher, content trust, sender authentication/trust, and conversation
    /// metadata remain visible. The complete typed fact remains available.
    Notification,
}

/// Shared report/canonical payload describing replacement text for a referenced
/// message.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MessageEdited<Publisher = MessagePublisherId> {
    /// Receipt-relative delivery advice: absent uses defaults, MAX is
    /// pull-only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery_delay: Option<std::time::Duration>,
    /// Untrusted in a report; harness-stamped in a canonical fact.
    pub publisher_extension_id: Publisher,
    /// Raw claimed Tau transcript target.
    pub agent_id: MessageAgentTarget,
    /// Opaque referenced base message.
    pub target: MessageFactRef,
    /// This version's read-only links; absent links are never inherited.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub links: Option<crate::MessageLinks>,
    /// Optional external actor described by the publisher.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor: Option<MessageParty>,
    /// Optional current-version native mentions, never inherited from the base.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mention_evidence: Option<crate::MessageMentionEvidence>,
    /// This report's explicit frozen parent snapshot; never inherited by
    /// projection.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_context: Option<crate::MessageReplyContext>,
    /// Optional descriptive conversation provenance.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conversation: Option<MessageConversation>,
    /// Untrusted replacement text.
    pub text: String,
    /// Publisher-reported immediate native before snapshot, not a history
    /// lookup.
    ///
    /// `None` means unavailable; `Some("")` means a known empty prior body.
    /// Snapshots over 131,072 UTF-8 bytes remain canonical but are not
    /// projected.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_text: Option<String>,
    /// Required bounded extension-private value.
    pub extension_data: MessageExtensionData,
}

impl<Publisher> MessageEdited<Publisher> {
    /// Whether a usable native before snapshot proves exact text equality.
    ///
    /// This says nothing about metadata equality. Core retains the raw fact but
    /// suppresses its model-facing item and wake, even if metadata changed.
    #[must_use]
    pub fn has_unchanged_text(&self) -> bool {
        self.previous_text
            .as_deref()
            .is_some_and(|before| before.len() <= MESSAGE_TEXT_MAX_BYTES && before == self.text)
    }

    /// Construct an edited-message payload with CBOR null extension data.
    pub fn new(
        publisher_extension_id: Publisher,
        agent_id: MessageAgentTarget,
        target: MessageFactRef,
        actor: Option<MessageParty>,
        conversation: Option<MessageConversation>,
        text: impl Into<String>,
    ) -> Self {
        Self {
            delivery_delay: None,
            publisher_extension_id,
            agent_id,
            target,
            links: None,
            actor,
            mention_evidence: None,
            reply_context: None,
            conversation,
            text: text.into(),
            previous_text: None,
            extension_data: MessageExtensionData::default(),
        }
    }

    /// Replace the publisher field while preserving the report payload exactly.
    pub fn with_publisher<Canonical>(
        self,
        publisher_extension_id: Canonical,
    ) -> MessageEdited<Canonical> {
        MessageEdited {
            delivery_delay: self.delivery_delay,
            publisher_extension_id,
            agent_id: self.agent_id,
            target: self.target,
            links: self.links,
            actor: self.actor,
            mention_evidence: self.mention_evidence,
            reply_context: self.reply_context,
            conversation: self.conversation,
            text: self.text,
            previous_text: self.previous_text,
            extension_data: self.extension_data,
        }
    }
}

/// Shared report/canonical payload describing deletion of a referenced message.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MessageDeleted<Publisher = MessagePublisherId> {
    /// Receipt-relative delivery advice: absent uses defaults, MAX is
    /// pull-only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery_delay: Option<std::time::Duration>,
    /// Untrusted in a report; harness-stamped in a canonical fact.
    pub publisher_extension_id: Publisher,
    /// Raw claimed Tau transcript target.
    pub agent_id: MessageAgentTarget,
    /// Opaque referenced base message.
    pub target: MessageFactRef,
    /// Optional external actor described by the publisher.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor: Option<MessageParty>,
    /// Optional descriptive conversation provenance.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conversation: Option<MessageConversation>,
    /// Required bounded extension-private value.
    pub extension_data: MessageExtensionData,
}

impl<Publisher> MessageDeleted<Publisher> {
    /// Construct a deleted-message payload with CBOR null extension data.
    pub fn new(
        publisher_extension_id: Publisher,
        agent_id: MessageAgentTarget,
        target: MessageFactRef,
        actor: Option<MessageParty>,
        conversation: Option<MessageConversation>,
    ) -> Self {
        Self {
            delivery_delay: None,
            publisher_extension_id,
            agent_id,
            target,
            actor,
            conversation,
            extension_data: MessageExtensionData::default(),
        }
    }

    /// Replace the publisher field while preserving the report payload exactly.
    pub fn with_publisher<Canonical>(
        self,
        publisher_extension_id: Canonical,
    ) -> MessageDeleted<Canonical> {
        MessageDeleted {
            delivery_delay: self.delivery_delay,
            publisher_extension_id,
            agent_id: self.agent_id,
            target: self.target,
            actor: self.actor,
            conversation: self.conversation,
            extension_data: self.extension_data,
        }
    }
}

/// Shared report/canonical payload describing movement of a referenced message.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MessageMoved<Publisher = MessagePublisherId> {
    /// Receipt-relative delivery advice: absent uses defaults, MAX is
    /// pull-only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery_delay: Option<std::time::Duration>,
    /// Untrusted in a report; harness-stamped in a canonical fact.
    pub publisher_extension_id: Publisher,
    /// Raw claimed Tau transcript target.
    pub agent_id: MessageAgentTarget,
    /// Opaque referenced base message.
    pub target: MessageFactRef,
    /// Optional untrusted source endpoint label; confers no routing authority.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// Optional untrusted destination endpoint label; confers no routing
    /// authority.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub destination: Option<String>,
    /// Required bounded extension-private value.
    pub extension_data: MessageExtensionData,
}

impl<Publisher> MessageMoved<Publisher> {
    /// Iterate over known presentation labels in travel order.
    pub fn labels(&self) -> impl Iterator<Item = (&'static str, &str)> {
        [
            ("source", self.source.as_deref()),
            ("target", self.destination.as_deref()),
        ]
        .into_iter()
        .filter_map(|(key, label)| Some((key, label?)))
    }

    /// Construct a moved-message payload with CBOR null extension data.
    pub fn new(
        publisher_extension_id: Publisher,
        agent_id: MessageAgentTarget,
        target: MessageFactRef,
        source: Option<String>,
        destination: Option<String>,
    ) -> Self {
        Self {
            delivery_delay: None,
            publisher_extension_id,
            agent_id,
            target,
            source,
            destination,
            extension_data: MessageExtensionData::default(),
        }
    }

    /// Replace the publisher field while preserving the report payload exactly.
    pub fn with_publisher<Canonical>(
        self,
        publisher_extension_id: Canonical,
    ) -> MessageMoved<Canonical> {
        MessageMoved {
            delivery_delay: self.delivery_delay,
            publisher_extension_id,
            agent_id: self.agent_id,
            target: self.target,
            source: self.source,
            destination: self.destination,
            extension_data: self.extension_data,
        }
    }
}

/// Shared report/canonical payload describing a reaction added to a referenced
/// message.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MessageReactionAdded<Publisher = MessagePublisherId> {
    /// Receipt-relative delivery advice: absent uses defaults, MAX is
    /// pull-only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery_delay: Option<std::time::Duration>,
    /// Untrusted in a report; harness-stamped in a canonical fact.
    pub publisher_extension_id: Publisher,
    /// Raw claimed Tau transcript target.
    pub agent_id: MessageAgentTarget,
    /// Opaque referenced base message.
    pub target: MessageFactRef,
    /// Optional external actor described by the publisher.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor: Option<MessageParty>,
    /// Optional descriptive conversation provenance.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conversation: Option<MessageConversation>,
    /// Untrusted publisher-defined reaction value.
    pub reaction: String,
    /// Required bounded extension-private value.
    pub extension_data: MessageExtensionData,
}

impl<Publisher> MessageReactionAdded<Publisher> {
    /// Construct a reaction-added payload with CBOR null extension data.
    pub fn new(
        publisher_extension_id: Publisher,
        agent_id: MessageAgentTarget,
        target: MessageFactRef,
        actor: Option<MessageParty>,
        conversation: Option<MessageConversation>,
        reaction: impl Into<String>,
    ) -> Self {
        Self {
            delivery_delay: None,
            publisher_extension_id,
            agent_id,
            target,
            actor,
            conversation,
            reaction: reaction.into(),
            extension_data: MessageExtensionData::default(),
        }
    }

    /// Replace the publisher field while preserving the report payload exactly.
    pub fn with_publisher<Canonical>(
        self,
        publisher_extension_id: Canonical,
    ) -> MessageReactionAdded<Canonical> {
        MessageReactionAdded {
            delivery_delay: self.delivery_delay,
            publisher_extension_id,
            agent_id: self.agent_id,
            target: self.target,
            actor: self.actor,
            conversation: self.conversation,
            reaction: self.reaction,
            extension_data: self.extension_data,
        }
    }
}

/// Shared report/canonical payload describing a reaction removed from a
/// referenced message.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MessageReactionRemoved<Publisher = MessagePublisherId> {
    /// Receipt-relative delivery advice: absent uses defaults, MAX is
    /// pull-only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery_delay: Option<std::time::Duration>,
    /// Untrusted in a report; harness-stamped in a canonical fact.
    pub publisher_extension_id: Publisher,
    /// Raw claimed Tau transcript target.
    pub agent_id: MessageAgentTarget,
    /// Opaque referenced base message.
    pub target: MessageFactRef,
    /// Optional external actor described by the publisher.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor: Option<MessageParty>,
    /// Optional descriptive conversation provenance.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conversation: Option<MessageConversation>,
    /// Untrusted publisher-defined reaction value.
    pub reaction: String,
    /// Required bounded extension-private value.
    pub extension_data: MessageExtensionData,
}

impl<Publisher> MessageReactionRemoved<Publisher> {
    /// Construct a reaction-removed payload with CBOR null extension data.
    pub fn new(
        publisher_extension_id: Publisher,
        agent_id: MessageAgentTarget,
        target: MessageFactRef,
        actor: Option<MessageParty>,
        conversation: Option<MessageConversation>,
        reaction: impl Into<String>,
    ) -> Self {
        Self {
            delivery_delay: None,
            publisher_extension_id,
            agent_id,
            target,
            actor,
            conversation,
            reaction: reaction.into(),
            extension_data: MessageExtensionData::default(),
        }
    }

    /// Replace the publisher field while preserving the report payload exactly.
    pub fn with_publisher<Canonical>(
        self,
        publisher_extension_id: Canonical,
    ) -> MessageReactionRemoved<Canonical> {
        MessageReactionRemoved {
            delivery_delay: self.delivery_delay,
            publisher_extension_id,
            agent_id: self.agent_id,
            target: self.target,
            actor: self.actor,
            conversation: self.conversation,
            reaction: self.reaction,
            extension_data: self.extension_data,
        }
    }
}

/// Shared report/canonical payload describing publisher-defined remote send
/// success.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MessageSent<Publisher = MessagePublisherId> {
    /// Untrusted in a report; harness-stamped in a canonical fact.
    pub publisher_extension_id: Publisher,
    /// Raw claimed Tau transcript target.
    pub agent_id: MessageAgentTarget,
    /// Publisher-scoped opaque base-message identifier.
    pub message_id: MessageFactId,
    /// Optional read-only links for the successfully sent message.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub links: Option<crate::MessageLinks>,
    /// Optional external recipient described by the publisher.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recipient: Option<MessageParty>,
    /// Optional descriptive conversation provenance.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conversation: Option<MessageConversation>,
    /// Untrusted sent text.
    pub text: String,
    /// Required bounded extension-private value.
    pub extension_data: MessageExtensionData,
}

impl<Publisher> MessageSent<Publisher> {
    /// Construct a sent-message payload with CBOR null extension data.
    pub fn new(
        publisher_extension_id: Publisher,
        agent_id: MessageAgentTarget,
        message_id: MessageFactId,
        recipient: Option<MessageParty>,
        conversation: Option<MessageConversation>,
        text: impl Into<String>,
    ) -> Self {
        Self {
            publisher_extension_id,
            agent_id,
            message_id,
            links: None,
            recipient,
            conversation,
            text: text.into(),
            extension_data: MessageExtensionData::default(),
        }
    }

    /// Replace the publisher field while preserving the report payload exactly.
    pub fn with_publisher<Canonical>(
        self,
        publisher_extension_id: Canonical,
    ) -> MessageSent<Canonical> {
        MessageSent {
            publisher_extension_id,
            agent_id: self.agent_id,
            message_id: self.message_id,
            links: self.links,
            recipient: self.recipient,
            conversation: self.conversation,
            text: self.text,
            extension_data: self.extension_data,
        }
    }
}

/// Validate and render one message fact as an ordinary provider context
/// message.
///
/// Non-message events return `None`; committed but universally invalid facts
/// return their deterministic failure reason without echoing untrusted
/// payloads.
#[must_use]
pub fn project_message_fact(
    event: &Event,
) -> Option<Result<MessageFactProjection, MessageProjectionFailure>> {
    project_message_fact_at(event, crate::UnixMicros::default())
}

/// Project a canonical fact with its journal admission time, including quotes.
pub fn project_message_fact_at(
    event: &Event,
    time: crate::UnixMicros,
) -> Option<Result<MessageFactProjection, MessageProjectionFailure>> {
    project_message_fact_occurrence(event, time, None)
}

/// Project with an optional journal position for local forwarding. The dotted
/// field cannot collide with producer-defined attributes, even in old journals.
pub fn project_message_fact_occurrence(
    event: &Event,
    time: crate::UnixMicros,
    current: Option<u64>,
) -> Option<Result<MessageFactProjection, MessageProjectionFailure>> {
    let view = MessageFactView::from_event(event)?;
    if let MessageFactView::Delivered(fact) = &view {
        if fact
            .source_locator
            .as_ref()
            .is_some_and(|s| s.instance() != fact.publisher_extension_id.as_str())
        {
            return Some(Err(MessageProjectionFailure::InvalidAttributes));
        }
        let duplicate_connection = fact.connection_id.is_some()
            && fact
                .attributes
                .iter()
                .any(|(name, _)| name == "connection_id");
        let metadata_bytes = if fact.attributes.is_empty() {
            0
        } else {
            serde_json::to_vec(&fact.attributes)
                .expect("validated attributes are JSON-serializable")
                .len()
        };
        if duplicate_connection
            || (!fact.attributes.is_empty()
                && fact.text.len().saturating_add(metadata_bytes) > MESSAGE_TEXT_MAX_BYTES)
        {
            return Some(Err(MessageProjectionFailure::InvalidAttributes));
        }
    }
    if AgentId::parse(view.agent_id().as_str()).is_err() {
        return Some(Err(MessageProjectionFailure::InvalidTarget));
    }
    if let Some(message_id) = view.message_id()
        && !valid_opaque_id(message_id.as_str())
    {
        return Some(Err(MessageProjectionFailure::InvalidMessageId));
    }
    if let Some(reference) = view.reference()
        && (MessagePublisherId::parse(reference.publisher_extension_id.as_str()).is_err()
            || !valid_opaque_id(reference.message_id.as_str()))
    {
        return Some(Err(MessageProjectionFailure::InvalidReference));
    }
    if let MessageFactView::Moved(fact) = &view
        && fact.labels().any(|(_, label)| !valid_display(label))
    {
        return Some(Err(MessageProjectionFailure::InvalidConversation));
    }
    if view.party().is_some_and(|party| !valid_party(party)) {
        return Some(Err(MessageProjectionFailure::InvalidParty));
    }
    if view
        .conversation()
        .is_some_and(|conversation| !valid_conversation(conversation))
    {
        return Some(Err(MessageProjectionFailure::InvalidConversation));
    }
    if let Some(reaction) = view.reaction()
        && (reaction.is_empty()
            || reaction.len() > REACTION_MAX_BYTES
            || reaction.chars().count() > REACTION_MAX_SCALARS)
    {
        return Some(Err(MessageProjectionFailure::InvalidReaction));
    }
    if let Some(text) = view.text() {
        if text.is_empty() && !matches!(view, MessageFactView::Edited(_)) {
            return Some(Err(MessageProjectionFailure::EmptyText));
        }
        if text.len() > MESSAGE_TEXT_MAX_BYTES {
            return Some(Err(MessageProjectionFailure::TextTooLarge));
        }
    }

    if let MessageFactView::Edited(fact) = &view
        && fact.has_unchanged_text()
    {
        return Some(Ok(MessageFactProjection {
            item: None,
            activates_model: false,
        }));
    }
    let reply = view.reply_context();
    let reply_attributes = reply.map(render_reply_attributes);
    let rendered = render_message_fact(&view, reply_attributes.as_deref(), time, current);
    let quote = reply
        .and_then(|reply| render_quoted_message_at(reply, time))
        .filter(|quote| quote.len() + reply_attributes.as_ref().map_or(0, String::len) <= 4_096)
        .filter(|quote| {
            !matches!(view, MessageFactView::Edited(_))
                || rendered.len() + quote.len() <= EDIT_NOTIFICATION_MAX_BYTES
        });
    let mut content = Vec::with_capacity(if reply.is_some() { 2 } else { 1 });
    content.push(ContentPart::Text { text: rendered });
    if let Some(quote) = quote {
        content.push(ContentPart::Text { text: quote });
    }
    Some(Ok(MessageFactProjection {
        item: Some(MessageItem {
            provider_content: Vec::new(),
            role: view.role(),
            content,
            phase: None,
            responses_raw_json: None,
        }),
        activates_model: view.activates_model(),
    }))
}

/// Exhaustive borrowed view of one concrete message fact.
enum MessageFactView<'a> {
    /// Delivered base message.
    Delivered(&'a MessageDelivered),
    /// Edited referenced message.
    Edited(&'a MessageEdited),
    /// Deleted referenced message.
    Deleted(&'a MessageDeleted),
    /// Moved referenced message.
    Moved(&'a MessageMoved),
    /// Reaction added to a referenced message.
    ReactionAdded(&'a MessageReactionAdded),
    /// Reaction removed from a referenced message.
    ReactionRemoved(&'a MessageReactionRemoved),
    /// Successfully sent base message.
    Sent(&'a MessageSent),
}

impl<'a> MessageFactView<'a> {
    /// Borrow a typed view from any of the canonical message event variants.
    fn from_event(event: &'a Event) -> Option<Self> {
        match event {
            Event::MessageDelivered(fact) => Some(Self::Delivered(fact)),
            Event::MessageEdited(fact) => Some(Self::Edited(fact)),
            Event::MessageDeleted(fact) => Some(Self::Deleted(fact)),
            Event::MessageMoved(fact) => Some(Self::Moved(fact)),
            Event::MessageReactionAdded(fact) => Some(Self::ReactionAdded(fact)),
            Event::MessageReactionRemoved(fact) => Some(Self::ReactionRemoved(fact)),
            Event::MessageSent(fact) => Some(Self::Sent(fact)),
            _ => None,
        }
    }

    /// Return the occurrence discriminator, omitting ordinary delivery.
    fn event_name(&self) -> Option<&'static str> {
        match self {
            Self::Delivered(_) => None,
            Self::Edited(_) => Some("edited"),
            Self::Deleted(_) => Some("deleted"),
            Self::Moved(_) => Some("moved"),
            Self::ReactionAdded(_) => Some("reaction_added"),
            Self::ReactionRemoved(_) => Some("reaction_removed"),
            Self::Sent(_) => Some("sent"),
        }
    }

    /// Borrow the authenticated publisher namespace.
    fn publisher(&self) -> &MessagePublisherId {
        match self {
            Self::Delivered(fact) => &fact.publisher_extension_id,
            Self::Edited(fact) => &fact.publisher_extension_id,
            Self::Deleted(fact) => &fact.publisher_extension_id,
            Self::Moved(fact) => &fact.publisher_extension_id,
            Self::ReactionAdded(fact) => &fact.publisher_extension_id,
            Self::ReactionRemoved(fact) => &fact.publisher_extension_id,
            Self::Sent(fact) => &fact.publisher_extension_id,
        }
    }

    /// Borrow the raw transcript target.
    fn agent_id(&self) -> &MessageAgentTarget {
        match self {
            Self::Delivered(fact) => &fact.agent_id,
            Self::Edited(fact) => &fact.agent_id,
            Self::Deleted(fact) => &fact.agent_id,
            Self::Moved(fact) => &fact.agent_id,
            Self::ReactionAdded(fact) => &fact.agent_id,
            Self::ReactionRemoved(fact) => &fact.agent_id,
            Self::Sent(fact) => &fact.agent_id,
        }
    }

    /// Borrow a base-message identifier when this is a base fact.
    fn message_id(&self) -> Option<&MessageFactId> {
        match self {
            Self::Delivered(fact) => Some(&fact.message_id),
            Self::Sent(fact) => Some(&fact.message_id),
            Self::Edited(_)
            | Self::Moved(_)
            | Self::Deleted(_)
            | Self::ReactionAdded(_)
            | Self::ReactionRemoved(_) => None,
        }
    }

    /// Borrow the opaque operation target when this is a reference fact.
    fn reference(&self) -> Option<&MessageFactRef> {
        match self {
            Self::Edited(fact) => Some(&fact.target),
            Self::Deleted(fact) => Some(&fact.target),
            Self::Moved(fact) => Some(&fact.target),
            Self::ReactionAdded(fact) => Some(&fact.target),
            Self::ReactionRemoved(fact) => Some(&fact.target),
            Self::Delivered(_) | Self::Sent(_) => None,
        }
    }

    /// Borrow the event-specific external party.
    fn party(&self) -> Option<&MessageParty> {
        match self {
            Self::Delivered(fact) => Some(&fact.sender),
            Self::Edited(fact) => fact.actor.as_ref(),
            Self::Deleted(fact) => fact.actor.as_ref(),
            Self::Moved(_) => None,
            Self::ReactionAdded(fact) => fact.actor.as_ref(),
            Self::ReactionRemoved(fact) => fact.actor.as_ref(),
            Self::Sent(fact) => fact.recipient.as_ref(),
        }
    }

    /// Borrow optional descriptive conversation metadata.
    fn conversation(&self) -> Option<&MessageConversation> {
        match self {
            Self::Delivered(fact) => fact.conversation.as_ref(),
            Self::Edited(fact) => fact.conversation.as_ref(),
            Self::Deleted(fact) => fact.conversation.as_ref(),
            Self::Moved(_) => None,
            Self::ReactionAdded(fact) => fact.conversation.as_ref(),
            Self::ReactionRemoved(fact) => fact.conversation.as_ref(),
            Self::Sent(fact) => fact.conversation.as_ref(),
        }
    }

    /// Borrow the reaction for reaction facts.
    fn reaction(&self) -> Option<&str> {
        match self {
            Self::ReactionAdded(fact) => Some(&fact.reaction),
            Self::ReactionRemoved(fact) => Some(&fact.reaction),
            Self::Delivered(_)
            | Self::Edited(_)
            | Self::Moved(_)
            | Self::Deleted(_)
            | Self::Sent(_) => None,
        }
    }

    /// Borrow the body for text-bearing facts.
    fn text(&self) -> Option<&str> {
        match self {
            Self::Delivered(fact) => Some(&fact.text),
            Self::Edited(fact) => Some(&fact.text),
            Self::Sent(fact) => Some(&fact.text),
            Self::Moved(_)
            | Self::Deleted(_)
            | Self::ReactionAdded(_)
            | Self::ReactionRemoved(_) => None,
        }
    }

    /// Borrow only this fact's valid optional native parent snapshot.
    fn reply_context(&self) -> Option<&crate::MessageReplyContext> {
        let context = match self {
            Self::Delivered(fact) => fact.reply_context.as_ref(),
            Self::Edited(fact) => fact.reply_context.as_ref(),
            _ => None,
        }?;
        context.valid().then_some(context)
    }

    /// Borrow explicit retrieval links without inferring them from quotes or
    /// history.
    fn links(&self) -> Option<&crate::MessageLinks> {
        match self {
            Self::Delivered(fact) => fact.links.as_ref(),
            Self::Edited(fact) => fact.links.as_ref(),
            Self::Sent(fact) => fact.links.as_ref(),
            _ => None,
        }
    }

    /// Derive the provider context role from the concrete fact type.
    fn role(&self) -> ContextRole {
        match self {
            Self::Sent(_) => ContextRole::Assistant,
            Self::Delivered(_)
            | Self::Edited(_)
            | Self::Moved(_)
            | Self::Deleted(_)
            | Self::ReactionAdded(_)
            | Self::ReactionRemoved(_) => ContextRole::ToolData,
        }
    }

    /// Return whether a live fact requests model activation.
    fn activates_model(&self) -> bool {
        !matches!(self, Self::Sent(_))
    }

    /// Whether this delivery requests concise notification metadata.
    fn is_notification(&self) -> bool {
        matches!(
            self,
            Self::Delivered(MessageDelivered {
                presentation: Some(MessagePresentation::Notification),
                ..
            })
        )
    }
}

/// Validate a universal opaque stable identifier.
fn valid_opaque_id(value: &str) -> bool {
    !value.is_empty() && value.len() <= MESSAGE_ID_MAX_BYTES
}

/// Validate party stable/display fields.
fn valid_party(party: &MessageParty) -> bool {
    !party.stable_id.is_empty()
        && party.stable_id.len() <= STABLE_ID_MAX_BYTES
        && party.display_name.as_deref().is_none_or(valid_display)
}

/// Validate conversation stable/display fields.
fn valid_conversation(conversation: &MessageConversation) -> bool {
    !conversation.stable_id.is_empty()
        && conversation.stable_id.len() <= STABLE_ID_MAX_BYTES
        && conversation
            .display_name
            .as_deref()
            .is_none_or(valid_display)
        && conversation.alias.as_deref().is_none_or(valid_display)
}

/// Validate one optional presentation label.
pub(crate) fn valid_display(value: &str) -> bool {
    value.len() <= DISPLAY_MAX_BYTES && value.chars().count() <= DISPLAY_MAX_SCALARS
}

/// Render one validated fact with centralized visible Unicode and XML escaping.
fn render_message_fact(
    view: &MessageFactView<'_>,
    reply_attributes: Option<&str>,
    time: crate::UnixMicros,
    current: Option<u64>,
) -> String {
    // Keep this common transport-neutral projection aligned with
    // SPEC-external-message-reports-and-facts.
    let mut output = time_attribute(time);
    if let Some(event_name) = view.event_name() {
        push_attribute(&mut output, "event", event_name);
    }
    push_attribute(&mut output, "publisher", view.publisher().as_str());
    if let Some(message_id) = view.message_id()
        && !view.is_notification()
    {
        push_attribute(&mut output, "message_ref", message_id.as_str());
    }
    if let Some(reference) = view.reference() {
        push_attribute(
            &mut output,
            "message_ref_publisher",
            reference.publisher_extension_id.as_str(),
        );
        push_attribute(&mut output, "message_ref", reference.message_id.as_str());
    }
    if !view.is_notification()
        && let Some(links) = view.links()
    {
        for (name, id) in [
            ("root_id", links.root_id.as_ref()),
            ("previous_id", links.previous_id.as_ref()),
            ("reply_to_id", links.reply_to_id.as_ref()),
        ] {
            if let Some(id) = id.filter(|id| valid_opaque_id(id.as_str())) {
                push_attribute(&mut output, name, id.as_str());
            }
        }
    }
    if let Some(party) = view.party() {
        let party_label = if matches!(view, MessageFactView::Sent(_)) {
            "recipient"
        } else {
            "sender"
        };
        if !view.is_notification() {
            if let MessageFactView::Delivered(fact) = view
                && let Some(connection_id) = fact.connection_id
            {
                push_attribute(&mut output, "connection_id", &connection_id.to_string());
            } else {
                push_attribute(&mut output, &format!("{party_label}_ref"), &party.stable_id);
            }
            if let Some(display) = &party.display_name {
                push_attribute(&mut output, &format!("{party_label}_display"), display);
            }
        }
        if !matches!(view, MessageFactView::Sent(_))
            && let Some(sender_auth) = party.sender_auth
        {
            push_attribute(&mut output, "sender_auth", sender_auth.as_str());
        }
        if !matches!(view, MessageFactView::Sent(_))
            && let Some(sender_trust) = party.sender_trust
        {
            push_attribute(&mut output, "sender_trust", sender_trust.as_str());
        }
    }
    if let Some(alias) = view
        .conversation()
        .and_then(|conversation| conversation.alias.as_deref())
    {
        push_attribute(&mut output, "conversation", alias);
    }
    if let MessageFactView::Delivered(fact) = view
        && let Some(source) = &fact.source_locator
    {
        push_attribute(&mut output, "source", &source.message_address());
        if let Some(seq) = current {
            push_attribute(&mut output, "route.current", &seq.to_string());
        }
    }
    if let MessageFactView::Moved(fact) = view {
        for (key, label) in fact.labels() {
            push_attribute(&mut output, key, label);
        }
    }
    if let Some(reaction) = view.reaction() {
        push_attribute(&mut output, "reaction", reaction);
    }
    let evidence = match view {
        MessageFactView::Delivered(fact) => fact.mention_evidence.as_ref(),
        MessageFactView::Edited(fact) => fact.mention_evidence.as_ref(),
        _ => None,
    };
    let mention_metadata = evidence.and_then(|evidence| {
        evidence.projection(view.text()?, !matches!(view, MessageFactView::Edited(_)))
    });
    if let Some(metadata) = &mention_metadata {
        push_attribute(&mut output, "mentions", metadata);
    }
    if let Some(attributes) = reply_attributes {
        output.push_str(attributes);
    }
    if let MessageFactView::Delivered(fact) = view {
        if fact.read_only {
            push_attribute(&mut output, "read_only", "true");
        }
        for (name, value) in fact.attributes.iter() {
            if fact.read_only && name == "read_only" {
                continue;
            }
            push_attribute(&mut output, name, value);
        }
    }
    if let MessageFactView::Edited(fact) = view {
        // Keep the established metadata when it fits. Large optional provenance
        // must not turn a short edit into an unbounded notification.
        if 1 + MESSAGE_PAYLOAD_ENVELOPE.name.len() + output.len()
            > EDIT_NOTIFICATION_MAX_BYTES - 2_048
        {
            output = time_attribute(time);
            push_attribute(&mut output, "event", "edited");
            push_attribute(&mut output, "publisher", view.publisher().as_str());
            push_attribute(
                &mut output,
                "message_ref_publisher",
                fact.target.publisher_extension_id.as_str(),
            );
            push_attribute(&mut output, "message_ref", fact.target.message_id.as_str());
            if let Some(mentions_self) = fact
                .mention_evidence
                .as_ref()
                .filter(|_| mention_metadata.is_some())
                .and_then(|e| e.mentions_self)
            {
                push_attribute(
                    &mut output,
                    "mentions",
                    &format!("{{\"mentions_self\":{mentions_self}}}"),
                );
            }
        }
        push_attribute(&mut output, "content_trust", "external");
        return crate::prompt_envelope::ContextEnvelope {
            tag: MESSAGE_PAYLOAD_ENVELOPE,
            args: &output,
            payload: Some(&edit_projection::render(fact)),
        }
        .to_string();
    }
    let body = match view.text() {
        Some(text) => {
            if !matches!(view, MessageFactView::Sent(_)) {
                push_attribute(&mut output, "content_trust", "external");
            }
            Some(visible_escape_message_body(text))
        }
        None => None,
    };
    crate::prompt_envelope::ContextEnvelope {
        tag: MESSAGE_PAYLOAD_ENVELOPE,
        args: &output,
        payload: body
            .as_deref()
            .map(|text| MESSAGE_PAYLOAD_ENVELOPE.escape_body(text))
            .as_deref(),
    }
    .to_string()
}

/// Escape only a bounded UTF-8 prefix, then cap its final escaped
/// representation.
fn edit_excerpt(text: &str) -> String {
    let mut end = text.len().min(EDIT_EXCERPT_MAX_BYTES);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    let visible = visible_escape_message_body(&text[..end]);
    let mut escaped = MESSAGE_PAYLOAD_ENVELOPE.escape_body(&visible).into_owned();
    if end < text.len() || escaped.len() > EDIT_EXCERPT_MAX_BYTES {
        let mut limit = escaped.len().min(EDIT_EXCERPT_MAX_BYTES);
        while !escaped.is_char_boundary(limit) {
            limit -= 1;
        }
        escaped.truncate(limit);
        escaped.push_str(" [truncated]");
    }
    escaped
}

/// Render relation metadata independently of whether optional parent text fits.
fn render_reply_attributes(reply: &crate::MessageReplyContext) -> String {
    let mut output = String::new();
    push_attribute(
        &mut output,
        "reply_relation",
        match reply.relation {
            crate::MessageReplyRelation::Reply => "reply",
            crate::MessageReplyRelation::ThreadRoot => "thread_root",
        },
    );
    push_reply_reference(
        &mut output,
        reply.reference.as_ref(),
        "reply_to_publisher",
        "reply_to",
    );
    output
}

/// Render a supplied parent body as a second text part, not a delivery or
/// speaker.
/// Include the delivery clock in the quote's complete rendered-byte budget.
pub(crate) fn render_quoted_message_at(
    reply: &crate::MessageReplyContext,
    time: crate::UnixMicros,
) -> Option<String> {
    let text = reply.text.as_deref().filter(|text| !text.is_empty())?;
    let visible = visible_escape_message_body(text);
    let envelope = crate::QUOTED_MESSAGE_PAYLOAD_ENVELOPE;
    let body = envelope.escape_body(&visible);
    if body.len() > 2_048 {
        return None;
    }
    let mut output = time_attribute(time);
    push_reply_reference(
        &mut output,
        reply.reference.as_ref(),
        "message_ref_publisher",
        "message_ref",
    );
    if let Some(author) = &reply.author {
        push_attribute(&mut output, "author", author);
    }
    if reply.excerpt {
        push_attribute(&mut output, "excerpt", "true");
    }
    push_attribute(&mut output, "content_trust", "external");
    let output = crate::prompt_envelope::ContextEnvelope {
        tag: envelope,
        args: &output,
        payload: Some(&body),
    }
    .to_string();
    (output.len() <= 4_096).then_some(output)
}

/// Keep canonical publisher identity separate from descriptive native
/// references.
fn push_reply_reference(
    output: &mut String,
    reference: Option<&crate::MessageReplyReference>,
    publisher_attribute: &str,
    reference_attribute: &str,
) {
    match reference {
        Some(crate::MessageReplyReference::Canonical(reference)) => {
            push_attribute(
                output,
                publisher_attribute,
                reference.publisher_extension_id.as_str(),
            );
            push_attribute(output, reference_attribute, reference.message_id.as_str());
        }
        Some(crate::MessageReplyReference::Descriptive(reference)) => {
            push_attribute(output, reference_attribute, reference);
        }
        None => {}
    }
}

/// Preserve body line feeds while exposing other structural Unicode as metadata
/// does.
fn visible_escape_message_body(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for (index, line) in value.split('\n').enumerate() {
        if index != 0 {
            escaped.push('\n');
        }
        escaped.push_str(&visible_escape_metadata(line));
    }
    escaped
}

impl MessageSenderAuth {
    /// Return the stable model-facing authentication label.
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::VerifiedAllowlisted => "verified_allowlisted",
            Self::VerifiedConversationAuthorized => "verified_conversation_authorized",
            Self::TrustedMembership => "trusted_membership",
        }
    }
}

impl MessageSenderTrust {
    /// Return the stable model-facing trust qualification.
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Untrusted => "untrusted",
        }
    }
}

/// Append one escaped XML-like attribute.
fn push_attribute(output: &mut String, name: &str, value: &str) {
    output.push(' ');
    output.push_str(name);
    output.push_str("=\"");
    output.push_str(&xml_escape(value));
    output.push('"');
}

/// Begin a fact's arguments with its registered admission time when known.
fn time_attribute(time: crate::UnixMicros) -> String {
    crate::format_envelope_time(time).map_or_else(String::new, |stamp| format!(" time=\"{stamp}\""))
}

/// Escape XML delimiters after making spoofing-prone Unicode visible.
fn xml_escape(value: &str) -> String {
    crate::escape_payload_envelope_attribute(&visible_escape_metadata(value))
}
