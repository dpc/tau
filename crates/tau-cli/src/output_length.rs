//! Content-free diagnostics for reasoning-only Chat Completions length stops.

use tau_proto::{
    ContextItem, OutputLengthDisposition, ProviderBackendKind, ProviderResponseFinished,
    ProviderStopReason,
};

/// Describe how much output was spent on reasoning and whether Tau will
/// continue.
pub(crate) fn chat_reasoning_length_message(finished: &ProviderResponseFinished) -> Option<String> {
    if finished.stop_reason != ProviderStopReason::Length
        || !finished
            .backend
            .as_ref()
            .is_some_and(|backend| backend.kind == ProviderBackendKind::ChatCompletions)
        || !finished.has_replay_safe_reasoning_only_output()
    {
        return None;
    }

    let amount = match finished
        .usage
        .as_ref()
        .map(|usage| usage.response_received_tokens)
    {
        Some(tokens) if 0 < tokens => format!("{tokens} reported output tokens"),
        _ => {
            let bytes: usize = finished
                .output_items
                .iter()
                .filter_map(|item| match item {
                    ContextItem::ReasoningText(reasoning) => Some(reasoning.text.len()),
                    _ => None,
                })
                .sum();
            format!("{bytes} retained reasoning bytes")
        }
    };
    let next = if matches!(
        finished.output_length_disposition,
        OutputLengthDisposition::ContinuationPlanned { .. }
    ) {
        "Continuing once from retained reasoning."
    } else {
        "No assistant answer or executable tool call was produced."
    };
    Some(format!(
        "Output limit reached during reasoning ({amount}). {next}"
    ))
}
