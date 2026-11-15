//! Configured-extension content keeps instructions separate from supplied data.

use serde::{Deserialize, Serialize};

/// Semantic content submitted by a configured extension, not a permission
/// grant.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "content", rename_all = "snake_case")]
pub enum InternalPromptContent {
    /// Configured reminders and extension-authored operational instructions.
    Notice(crate::ContextNotice),
    /// External, observed, or quoted content without instruction authority.
    Data(crate::ContextMessage),
}

impl InternalPromptContent {
    /// Borrow a UI-only view of the original body, without model framing.
    #[must_use]
    pub fn ui_body(&self) -> InternalPromptBody<'_> {
        InternalPromptBody(self.body())
    }
    /// Classify the semantic content kind, never its descriptive role or body.
    #[must_use]
    pub const fn authority(&self) -> crate::ContextAuthority {
        match self {
            Self::Notice(_) => crate::ContextAuthority::System,
            Self::Data(_) => crate::ContextAuthority::ToolData,
        }
    }

    /// Render producer content inside the authenticated extension frame.
    #[must_use]
    pub fn render(&self) -> String {
        match self {
            Self::Notice(notice) => notice
                .render(&[])
                .expect("empty source attributes are valid"),
            Self::Data(message) if message.is_plain_text() => message.body().to_owned(),
            Self::Data(message) => message.render(),
        }
    }

    /// Borrow the producer's original body for display and diagnostics.
    #[must_use]
    pub fn body(&self) -> &str {
        match self {
            Self::Notice(notice) => notice.body(),
            Self::Data(message) => message.body(),
        }
    }
}

/// Original producer body for UI rendering, never reconstructed from envelopes.
#[derive(Clone, Copy, Debug)]
pub struct InternalPromptBody<'a>(
    /// Borrowed semantic body, including literal markup and whitespace.
    &'a str,
);

impl<'a> InternalPromptBody<'a> {
    /// Expose body bytes at the final display boundary.
    #[must_use]
    pub fn as_str(self) -> &'a str {
        self.0
    }
}
