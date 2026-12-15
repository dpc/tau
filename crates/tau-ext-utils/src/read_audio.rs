//! Native audio inspection uses only the same Blob RPC authority as image
//! inspection.

use tau_proto::{
    AudioContent, BlobKey, PcmWav, ToolResultContentPart, ToolUseState, ToolUseStatus,
};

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
            description: Some("Listen to a WAV blob (16-bit PCM, mono or stereo, 8–48 kHz, at least 25 ms, up to 8 MiB). Pass the blob key, not a path.".into()),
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

/// Return only verified PCM, a duration and byte-free presentation metadata.
pub(super) fn prepare(key: &BlobKey, bytes: &[u8]) -> Result<ReadImageOutput, String> {
    let wav = PcmWav::parse(bytes).ok_or(
        "expected a WAV file with 16-bit PCM, mono or stereo, 8–48 kHz and at least 25 ms",
    )?;
    let duration = wav.duration_ms();
    let result = tau_proto::ToolOutput::new()
        .custom_header("duration_ms", duration.to_string())
        .into_cbor()
        .expect("valid duration");
    Ok(ReadImageOutput {
        result,
        provider_content: vec![ToolResultContentPart::Audio(AudioContent {
            data: wav.encode().into(),
        })],
        display: ToolUseState {
            args: tau_proto::blob_uri(key),
            info_chips: vec![format!("{duration} ms")],
            status: ToolUseStatus::Success,
            status_text: "ok".into(),
            ..Default::default()
        },
    })
}
