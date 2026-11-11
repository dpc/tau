use super::*;

/// Keep text-only records readable while carrying all rich producer metadata.
#[derive(Serialize, Deserialize)]
#[serde(untagged)]
pub(super) enum MessageWire {
    /// Historical body-only content.
    Text(String),
    /// Complete shared semantic content.
    Content {
        /// Plain body.
        body: String,
        /// Keep the rich wire fields flat without inflating every carrier.
        #[serde(flatten)]
        metadata: Box<MessageMetadata>,
    },
}

impl From<MessageWire> for ContextMessage {
    fn from(wire: MessageWire) -> Self {
        match wire {
            MessageWire::Text(body) => Self::builder(body),
            MessageWire::Content { body, metadata } => Self {
                body,
                metadata: (!metadata.is_empty()).then_some(metadata),
            },
        }
    }
}

impl From<ContextMessage> for MessageWire {
    fn from(message: ContextMessage) -> Self {
        if message.is_plain_text() {
            Self::Text(message.body)
        } else {
            Self::Content {
                body: message.body,
                metadata: message.metadata.unwrap_or_default(),
            }
        }
    }
}
