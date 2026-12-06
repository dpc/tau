//! Configured-extension content keeps instructions separate from supplied data.

use serde::{Deserialize, Serialize, de};

/// Semantic content submitted by a configured extension, not a permission
/// grant.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum InternalPromptContent {
    /// Configured reminders and extension-authored operational instructions.
    Notice(crate::ContextNotice),
    /// External, observed, or quoted content without instruction authority.
    Data(crate::ContextMessage),
    /// Successive participant messages from a single captured turn.
    CapturedTurn(crate::CapturedTurn),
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
            Self::Data(_) | Self::CapturedTurn(_) => crate::ContextAuthority::ToolData,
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
            Self::CapturedTurn(turn) => turn
                .parts()
                .iter()
                .map(crate::ContextMessage::render)
                .collect::<Vec<_>>()
                .join("\n"),
        }
    }

    /// Borrow the producer's original body for display and diagnostics.
    #[must_use]
    pub fn body(&self) -> &str {
        match self {
            Self::Notice(notice) => notice.body(),
            Self::Data(message) => message.body(),
            Self::CapturedTurn(turn) => turn.unsplit().body(),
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

/// Preserve the old Data tag and original content on both requests and facts.
#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Wire<N, M, P> {
    Notice {
        content: N,
    },
    Data {
        content: M,
        #[serde(skip_serializing_if = "Option::is_none")]
        captured_turn: Option<Parts<P>>,
    },
}

#[derive(Serialize, Deserialize)]
struct Parts<P> {
    /// Ordered messages for this one occurrence.
    parts: P,
}

impl Serialize for InternalPromptContent {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let wire = match self {
            Self::Notice(content) => Wire::Notice { content },
            Self::Data(content) => Wire::Data {
                content,
                captured_turn: None,
            },
            Self::CapturedTurn(turn) => Wire::Data {
                content: turn.unsplit(),
                captured_turn: Some(Parts {
                    parts: turn.parts(),
                }),
            },
        };
        wire.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for InternalPromptContent {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Ok(match Wire::deserialize(deserializer)? {
            Wire::Notice { content } => Self::Notice(content),
            Wire::Data {
                content,
                captured_turn: None,
            } => Self::Data(content),
            Wire::Data {
                content,
                captured_turn: Some(parts),
            } => Self::CapturedTurn(
                crate::CapturedTurn::new(content, parts.parts).map_err(de::Error::custom)?,
            ),
        })
    }
}

#[cfg(test)]
mod tests;
