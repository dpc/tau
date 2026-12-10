//! Project blob references into ordinary agent input before admission and
//! review.

use std::time::Duration;

use serde::Deserialize;
use serde::de::Error as _;
use tau_proto::{BlobReference, CborValue};

/// The exact text and delivery advice passed to existing agent-message paths.
#[derive(Debug, PartialEq)]
pub struct MessageArgs {
    /// Destination supplied by the caller, still subject to address resolution.
    pub recipient_id: String,
    /// Immutable text, including any explicitly disclosed blob references.
    pub message: String,
    /// Optional receiver-relative activation advice.
    pub delivery_delay: Option<Duration>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    recipient_id: String,
    #[serde(default)]
    message: String,
    #[serde(default, deserialize_with = "agent_attachments")]
    attachments: Vec<Attachment>,
    attachment_mode: Option<AttachmentMode>,
    #[serde(default, rename = "options")]
    _options: AgentOptions,
    delivery_delay: Option<Duration>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Attachment {
    blob: BlobReference,
}

fn agent_attachments<'de, D: serde::Deserializer<'de>>(
    input: D,
) -> Result<Vec<Attachment>, D::Error> {
    Vec::deserialize(input).map_err(|error| {
        D::Error::custom(format!(
            "agent attachments take only {{blob: <Tau blob ID>}}: {error}"
        ))
    })
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum AttachmentMode {
    Reference,
    Upload,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct AgentOptions {}

/// Validate the tool's agent/CLI contract before any publication or blob I/O.
pub fn parse_message_args(arguments: &CborValue) -> Result<MessageArgs, String> {
    let input: Input = arguments
        .deserialized()
        .map_err(|e| format!("invalid message arguments: {e}"))?;
    if input.recipient_id.trim().is_empty() {
        return Err("`recipient_id` must not be empty".to_owned());
    }
    let mut message = input.message;
    match (input.attachments.is_empty(), input.attachment_mode) {
        (true, None) if message.trim().is_empty() => {
            return Err("text or attachments required".into());
        }
        (true, None) => {}
        (true, Some(_)) => return Err("`attachment_mode` requires attachments".into()),
        (false, _) if input.recipient_id.starts_with("!cli-") => {
            return Err("CLI replies do not support attachments".into());
        }
        (false, Some(AttachmentMode::Upload)) => {
            return Err("agent messages support reference attachments only".into());
        }
        (false, None | Some(AttachmentMode::Reference)) => {
            if input.attachments.len() > 10 {
                return Err("at most 10 attachments per message".into());
            }
            for attachment in input.attachments {
                if !message.is_empty() {
                    message.push('\n');
                }
                message.push_str(&tau_proto::blob_reference(attachment.blob.key()));
            }
        }
    }
    Ok(MessageArgs {
        recipient_id: input.recipient_id,
        message,
        delivery_delay: input.delivery_delay,
    })
}
