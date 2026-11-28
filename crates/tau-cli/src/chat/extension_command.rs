//! Local extension controls shared by interactive and headless clients.

use tau_proto::{
    ExtensionName, HarnessInputMessage, ProtocolVersion, UiDebugEventStatsRequest,
    UiRetryExtensionRequest,
};

const USAGE: &str = "usage: :extension stats [name] | :extension restart [name]";
const DEBUG_USAGE: &str = ":debug-show-event-stats <extension>";

enum Operation {
    Stats,
    Restart,
}

/// Recognize both command spellings, keeping invalid local commands out of
/// prompts.
pub(crate) fn parse(text: &str) -> Result<Option<HarnessInputMessage>, &'static str> {
    let mut parts = text.split_whitespace();
    let (operation, required, usage) = match parts.next() {
        Some(":extension") => match parts.next() {
            Some("restart") => (Operation::Restart, false, USAGE),
            Some("stats") => (Operation::Stats, false, USAGE),
            _ => return Err(USAGE),
        },
        Some(":debug-show-event-stats") => (Operation::Stats, true, DEBUG_USAGE),
        _ => return Ok(None),
    };
    let extension_name = parts
        .next()
        .map(ExtensionName::parse)
        .transpose()
        .map_err(|_| usage)?;
    if (required && extension_name.is_none()) || parts.next().is_some() {
        return Err(usage);
    }
    Ok(Some(match operation {
        Operation::Stats => {
            HarnessInputMessage::UiDebugEventStatsRequest(UiDebugEventStatsRequest {
                extension_name,
            })
        }
        Operation::Restart => {
            HarnessInputMessage::UiRetryExtensionRequest(UiRetryExtensionRequest { extension_name })
        }
    }))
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
