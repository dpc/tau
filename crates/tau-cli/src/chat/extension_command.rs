//! Local extension controls shared by interactive and headless clients.

use tau_proto::{
    ExtensionName, HarnessInputMessage, ProtocolVersion, UiDebugEventStatsRequest,
    UiRetryExtensionRequest,
};

const USAGE: &str = "usage: :extension stats [name] | :extension restart [name]";

enum Operation {
    Stats,
    Restart,
}

/// Recognize extension controls, keeping invalid local commands out of prompts.
pub(crate) fn parse(text: &str) -> Result<Option<HarnessInputMessage>, &'static str> {
    let mut parts = text.split_whitespace();
    if parts.next() != Some(":extension") {
        return Ok(None);
    }
    let operation = match parts.next() {
        Some("restart") => Operation::Restart,
        Some("stats") => Operation::Stats,
        _ => return Err(USAGE),
    };
    let extension_name = parts
        .next()
        .map(ExtensionName::parse)
        .transpose()
        .map_err(|_| USAGE)?;
    if parts.next().is_some() {
        return Err(USAGE);
    }
    Ok(Some(match operation {
        Operation::Stats => stats_request(extension_name),
        Operation::Restart => {
            HarnessInputMessage::UiRetryExtensionRequest(UiRetryExtensionRequest {
                restart_running: extension_name.is_some(),
                extension_name,
            })
        }
    }))
}

/// Request a named extension's counters or the bounded overview.
pub(crate) fn stats_request(extension_name: Option<ExtensionName>) -> HarnessInputMessage {
    HarnessInputMessage::UiDebugEventStatsRequest(UiDebugEventStatsRequest { extension_name })
}

/// Check the admitted harness revision before sending a newer request shape.
pub(crate) fn support_error(
    message: &HarnessInputMessage,
    version: Option<ProtocolVersion>,
) -> Option<&'static str> {
    match message {
        HarnessInputMessage::UiRetryExtensionRequest(_)
            if version < Some(ProtocolVersion::new(4, 1)) =>
        {
            Some("extension restart requires a harness with protocol 4.1 or newer")
        }
        HarnessInputMessage::UiDebugEventStatsRequest(req)
            if req.extension_name.is_none() && version < Some(ProtocolVersion::new(29, 4)) =>
        {
            Some(
                "extension stats overview requires protocol 29.4; use :extension stats <name> on this harness",
            )
        }
        _ => None,
    }
}
