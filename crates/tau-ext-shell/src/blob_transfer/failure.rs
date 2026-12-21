//! Shell presentation of local blob transfer failures.

use std::io;

use tau_blob::{SizeLimitExceeded, SizeLimitKind};
use tau_proto::ToolOutput;

/// A local transfer failure with optional structured size facts.
#[derive(Debug)]
pub(super) enum Failure {
    Message(String),
    Size(SizeLimitExceeded),
}

impl From<String> for Failure {
    fn from(message: String) -> Self {
        Self::Message(message)
    }
}

impl Failure {
    pub(super) fn io(error: io::Error, context: impl FnOnce() -> String) -> Self {
        if let Some(limit) = error
            .get_ref()
            .and_then(|cause| cause.downcast_ref::<SizeLimitExceeded>())
        {
            Self::Size(*limit)
        } else {
            Self::Message(format!("{}: {error}", context()))
        }
    }

    pub(super) fn stored(limit_bytes: u64, observed_bytes: u64, at_least: bool) -> Self {
        Self::Size(SizeLimitExceeded {
            kind: SizeLimitKind::Stored,
            limit_bytes,
            observed_bytes,
            at_least,
        })
    }

    pub(super) fn presentation(self) -> (String, ToolOutput) {
        let details = ToolOutput::new();
        match self {
            Self::Message(message) => (message.clone(), details.body(message)),
            Self::Size(size) => {
                let (observed_header, minimum) = if size.at_least {
                    ("observed_at_least_bytes", ">=")
                } else {
                    ("observed_bytes", "")
                };
                let kind = size.kind.as_str();
                (
                    // The terminal allows 48 columns including its ": " prefix.
                    format!(
                        "{kind}: {minimum}{} > {} B",
                        size.observed_bytes, size.limit_bytes
                    ),
                    details
                        .custom_header("limit_kind", kind)
                        .custom_header("limit_bytes", size.limit_bytes.to_string())
                        .custom_header(observed_header, size.observed_bytes.to_string()),
                )
            }
        }
    }
}
