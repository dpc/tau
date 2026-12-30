//! Configured-extension content keeps instructions separate from supplied data.

use serde::{Deserialize, Serialize, de, ser};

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
    /// One transcript with a whole-utterance audio reference.
    DataWithAudio(crate::ContextMessage, Box<crate::AudioReference>),
    /// One recording for the entire ordered turn, not one per part.
    CapturedTurnWithAudio(crate::CapturedTurn, Box<crate::AudioReference>),
}

impl InternalPromptContent {
    /// Borrow the recording without inspecting transcript text.
    pub fn audio(&self) -> Option<&crate::AudioReference> {
        match self {
            Self::DataWithAudio(_, audio) | Self::CapturedTurnWithAudio(_, audio) => Some(audio),
            _ => None,
        }
    }

    /// Remove the fetchable descriptor before generic delivery.
    pub fn clear_audio(&mut self) {
        *self = match self {
            Self::DataWithAudio(message, _) => Self::Data(message.clone()),
            Self::CapturedTurnWithAudio(turn, _) => Self::CapturedTurn(turn.clone()),
            _ => return,
        }
    }

    /// Attach one bounded reference to Data with a nonempty rendered
    /// transcript.
    pub fn with_audio(self, audio: crate::AudioReference) -> Result<Self, &'static str> {
        self.validate_audio(&audio)?;
        match self {
            Self::Data(message) => Ok(Self::DataWithAudio(message, Box::new(audio))),
            Self::CapturedTurn(turn) => Ok(Self::CapturedTurnWithAudio(turn, Box::new(audio))),
            _ => Err("expected a transcript without audio"),
        }
    }

    fn validate_audio(&self, audio: &crate::AudioReference) -> Result<(), &'static str> {
        if !(1..=8 * 1024 * 1024).contains(&audio.blob.size.get()) {
            return Err("prompt audio must contain 1 byte to 8 MiB");
        }
        if let Self::Data(message) | Self::DataWithAudio(message, _) = self
            && message.is_plain_text()
            && message.body().is_empty()
        {
            return Err("prompt audio requires a nonempty transcript");
        }
        Ok(())
    }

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
            Self::Data(_)
            | Self::CapturedTurn(_)
            | Self::DataWithAudio(..)
            | Self::CapturedTurnWithAudio(..) => crate::ContextAuthority::ToolData,
        }
    }

    /// Render producer content inside the authenticated extension frame.
    #[must_use]
    pub fn render(&self) -> String {
        match self {
            Self::Notice(notice) => notice
                .render(&[])
                .expect("empty source attributes are valid"),
            Self::Data(message) | Self::DataWithAudio(message, _) if message.is_plain_text() => {
                message.body().to_owned()
            }
            Self::Data(message) | Self::DataWithAudio(message, _) => message.render(),
            Self::CapturedTurn(turn) | Self::CapturedTurnWithAudio(turn, _) => turn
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
            Self::Data(message) | Self::DataWithAudio(message, _) => message.body(),
            Self::CapturedTurn(turn) | Self::CapturedTurnWithAudio(turn, _) => {
                turn.unsplit().body()
            }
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
enum Wire<N, M, P, A> {
    Notice {
        content: N,
    },
    Data {
        content: M,
        #[serde(skip_serializing_if = "Option::is_none")]
        captured_turn: Option<Parts<P>>,
        #[serde(skip_serializing_if = "Option::is_none")]
        audio: Option<A>,
    },
}

#[derive(Serialize, Deserialize)]
struct Parts<P> {
    /// Ordered messages for this one occurrence.
    parts: P,
}

impl Serialize for InternalPromptContent {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let audio = self.audio();
        if let Some(audio) = audio {
            self.validate_audio(audio).map_err(ser::Error::custom)?;
        }
        let wire = match self {
            Self::Notice(content) => Wire::Notice { content },
            Self::Data(content) | Self::DataWithAudio(content, _) => Wire::Data {
                audio,
                content,
                captured_turn: None,
            },
            Self::CapturedTurn(turn) | Self::CapturedTurnWithAudio(turn, _) => Wire::Data {
                audio,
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
                captured_turn,
                audio,
            } => {
                let transcript = match captured_turn {
                    None => Self::Data(content),
                    Some(parts) => Self::CapturedTurn(
                        crate::CapturedTurn::new(content, parts.parts)
                            .map_err(de::Error::custom)?,
                    ),
                };
                match audio {
                    None => transcript,
                    Some(audio) => transcript.with_audio(audio).map_err(de::Error::custom)?,
                }
            }
        })
    }
}

#[cfg(test)]
mod tests;
