use tau_proto::{CborValue, ToolCallId, ToolName, ToolUseBlobOutput, ToolUseState, ToolUseStatus};

use crate::tool_render::synthesize_fallback_display;

/// Canonical outcome that owns a terminal tool row's displayed status.
#[derive(Clone, Copy)]
pub(super) enum TerminalToolOutcome<'a> {
    /// The terminal event returns output, which can describe an operation
    /// failure.
    Result,
    /// The terminal event reports failure with this canonical message.
    Error { canonical_message: &'a str },
    /// The terminal event reports cancellation.
    Cancelled,
}

impl TerminalToolOutcome<'_> {
    /// Settle the producer's status using the canonical terminal event.
    pub(super) fn status(self, reported: ToolUseStatus) -> ToolUseStatus {
        match self {
            Self::Result => match reported {
                ToolUseStatus::InProgress => ToolUseStatus::Success,
                status => status,
            },
            Self::Error { .. } => ToolUseStatus::Error,
            Self::Cancelled => ToolUseStatus::Warning,
        }
    }
}

/// Borrowed fields shared by foreground and background tool-error terminals.
pub(super) struct BorrowedToolError<'a> {
    /// Stable call identity used to finish runtime state.
    pub(super) call_id: &'a ToolCallId,
    /// Generic tool identity rendered in the terminal row.
    pub(super) tool_name: &'a ToolName,
    /// Canonical terminal error message.
    pub(super) message: &'a str,
    /// Optional structured details used by generic delegate fallback rendering.
    pub(super) details: Option<&'a CborValue>,
    /// Optional producer-supplied generic display descriptor.
    pub(super) descriptor: Option<&'a ToolUseState>,
    /// Whether this terminal belongs to the user-facing conversation.
    pub(super) originator_is_user: bool,
}

/// Settles a producer descriptor's status for its canonical terminal event.
///
/// Results carry output, not proof that the underlying operation succeeded:
/// completed error and warning descriptors retain their severity and labels.
/// Stale progress becomes success. Error and cancellation events override
/// conflicting hints and clear stale pending output slots without dropping
/// ready blob links or other presentation metadata.
pub(super) fn normalize_terminal_tool_use_state(
    mut descriptor: ToolUseState,
    outcome: TerminalToolOutcome<'_>,
) -> ToolUseState {
    let status = outcome.status(descriptor.status);
    match outcome {
        TerminalToolOutcome::Result => {
            if matches!(status, ToolUseStatus::Error | ToolUseStatus::Warning) {
                if descriptor.status_text.trim().is_empty() {
                    descriptor.status_text = if status == ToolUseStatus::Error {
                        "err"
                    } else {
                        "warn"
                    }
                    .to_owned();
                }
            } else {
                descriptor.status_text = "ok".to_owned();
            }
        }
        TerminalToolOutcome::Error { canonical_message } => {
            let retain_producer_label = descriptor.status == ToolUseStatus::Error
                && !descriptor.status_text.trim().is_empty();
            if !retain_producer_label {
                descriptor.status_text = if canonical_message.trim().is_empty() {
                    "err".to_owned()
                } else {
                    let fallback =
                        synthesize_fallback_display("", Some(canonical_message)).status_text;
                    if fallback.trim().is_empty() {
                        "err".to_owned()
                    } else {
                        fallback
                    }
                };
            }
        }
        TerminalToolOutcome::Cancelled => {
            descriptor.status_text = "cancelled".to_owned();
        }
    }
    if matches!(descriptor.blob_output, Some(ToolUseBlobOutput::Pending)) {
        descriptor.blob_output = None;
    }
    descriptor.status = status;
    descriptor
}
