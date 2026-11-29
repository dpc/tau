//! Command-mode entry points for protocol I/O diagnostics.

use tau_cli_term::{CommandName, CompletionData, CompletionItem};
use tau_proto::ExtensionName;

/// The reserved built-in root for diagnostics.
pub(crate) const ROOT: &str = ":debug";

const EXTENSION_EVENT_STATS: &str = "extension-event-stats";
const UI_EVENT_STATS: &str = "ui-event-stats";
const USAGE: &str = "usage: :debug extension-event-stats <name> | :debug ui-event-stats";

/// Which connection to inspect.
pub(crate) enum DebugCommand {
    UiEventStats,
    ExtensionEventStats(ExtensionName),
}

/// Offer the debug subcommands in alphabetical order.
pub(crate) fn register_completion(data: &CompletionData) {
    data.set_arg_completions(
        CommandName::new(ROOT),
        vec![
            CompletionItem::new(
                EXTENSION_EVENT_STATS,
                "Request cumulative protocol byte/count counters for an extension",
            ),
            CompletionItem::new(
                UI_EVENT_STATS,
                "Print cumulative UI event byte/count counters for this client",
            ),
        ],
    );
}

/// Recognize the reserved namespace and validate the chosen report's arguments.
pub(crate) fn parse(text: &str) -> Result<Option<DebugCommand>, &'static str> {
    let mut words = text.split_whitespace();
    if words.next() != Some(ROOT) {
        return Ok(None);
    }
    match (words.next(), words.next(), words.next()) {
        (Some(UI_EVENT_STATS), None, None) => Ok(Some(DebugCommand::UiEventStats)),
        (Some(EXTENSION_EVENT_STATS), Some(name), None) => ExtensionName::parse(name)
            .map(DebugCommand::ExtensionEventStats)
            .map(Some)
            .map_err(|_| USAGE),
        _ => Err(USAGE),
    }
}
