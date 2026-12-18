//! Native audio inspection uses only the same Blob RPC authority as image
//! inspection.

use tau_proto::{
    AudioContent, BlobKey, ToolResultContentPart, ToolUseState, ToolUseStats, ToolUseStatus,
};

use crate::blob_image::media_display;
use crate::read_image::ReadImageOutput;

/// Internal and model-visible local name.
pub(super) const NAME: &str = "read_audio";

/// Advertise a foreground-only, key-only reader with an explicit route
/// requirement.
pub(super) fn registration() -> tau_proto::ToolRegistrationDeclared {
    tau_proto::ToolRegistrationDeclared {
        tool: tau_proto::ToolSpec {
            exec_signature: None,
            cancellable: true,
            provider_scope: None,
            name: tau_proto::ToolName::new(NAME),
            model_visible_name: None,
            description: Some("Listen to an audio blob (WAV, MP3, M4A, WebM or Ogg including Opus, up to 8 MiB). The entire file including metadata goes to the provider. Pass the blob key, not a path.".into()),
            tool_type: tau_proto::ToolType::Function,
            parameters: Some(serde_json::json!({
                "type":"object", "properties":{"key":{"type":"string","pattern":tau_proto::BLOB_ARGUMENT_PATTERN}},
                "required":["key"], "additionalProperties":false
            })),
            format: None,
            tags: vec![tau_proto::ToolTag::new("blob:read:audio"),tau_proto::ToolTag::new("provider-content:audio"),tau_proto::ToolTag::new(tau_proto::TURN_DATA_FETCH_TOOL_TAG)],
            enabled_by_default:true,
            background_support:Some(tau_proto::BackgroundSupport::Never),
            examples: vec![],
        },
        tool_group:Some(tau_proto::ToolGroup{name:tau_proto::ToolGroupName::new("blob"),prompt_fragment:None}),
        prompt_fragment:None,
    }
}

/// Attach original audio and expose only its MIME type in the result text.
pub(super) fn prepare(key: &BlobKey, bytes: &[u8]) -> Result<ReadImageOutput, String> {
    let mime =
        tau_proto::audio_mime_type(bytes).ok_or("expected WAV, MP3, M4A, WebM or Ogg audio")?;
    let result = tau_proto::ToolOutput::new()
        .custom_header("mime_type", mime)
        .into_cbor()
        .expect("valid MIME type");
    Ok(ReadImageOutput {
        result,
        provider_content: vec![ToolResultContentPart::Audio(AudioContent {
            data: bytes.into(),
        })],
        display: ToolUseState {
            info_chips: vec![mime.into()],
            stats: ToolUseStats {
                bytes: Some(bytes.len() as u64),
                ..Default::default()
            },
            ..media_display(Some(key), ToolUseStatus::Success, "ok")
        },
    })
}
