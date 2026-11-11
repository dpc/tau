//! Typed external web results serialized by the shared tool-response contract.

use std::fmt::Write as _;

use tau_proto::ToolOutput;

use crate::{WebAdapter, WebOperation};

/// A successful external result with locally selected provenance metadata.
///
/// Serialization follows
/// [SPEC-context-output-formatting].
///
/// [SPEC-context-output-formatting]: ../../tau-harness/specs/SPEC-context-output-formatting.md#canonical-tool-text
/// Only the body comes from the remote service; it cannot supply trusted
/// headers.
pub(crate) struct WebContent<'a> {
    /// Locally selected adaptation path, not authentication of remote claims.
    pub(crate) adapter: WebAdapter,
    /// Operation performed by the adapter.
    pub(crate) operation: WebOperation,
    /// Untrusted remote text, including any provider-returned metadata.
    pub(crate) body: &'a str,
}

impl WebContent<'_> {
    /// Serialize through `ToolResponse`, preserving LF and visible control
    /// escapes.
    pub(crate) fn output(&self) -> ToolOutput {
        let mut body = String::with_capacity(self.body.len());
        for character in self.body.chars() {
            if character != '\n' && tau_proto::requires_visible_escape(character) {
                let _ = write!(body, "\\u{{{:04X}}}", character as u32);
            } else {
                body.push(character);
            }
        }
        ToolOutput::new()
            .custom_header("adapter", self.adapter.as_str())
            .custom_header("operation", self.operation.as_str())
            .body(body)
    }
}
