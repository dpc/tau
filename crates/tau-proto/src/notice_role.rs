use serde::{Deserialize, Serialize};

/// Descriptive notice purpose; no variant grants authority or controls
/// delivery.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub enum NoticeRole {
    /// Ordinary informational content.
    #[default]
    Information,
    /// Advice whose provenance is established separately by the harness.
    Advisory,
    /// An unfamiliar descriptive purpose, preserving its exact spelling.
    Custom(String),
}

impl NoticeRole {
    /// Parse a bounded, nonempty purpose without changing unfamiliar spellings.
    pub fn parse(value: impl Into<String>) -> Result<Self, String> {
        let value = value.into();
        if value.is_empty() || value.len() > 128 {
            return Err("notice role must contain 1 to 128 UTF-8 bytes".to_owned());
        }
        Ok(match value.as_str() {
            "information" => Self::Information,
            "advisory" => Self::Advisory,
            _ => Self::Custom(value),
        })
    }

    /// Borrow the plain-string wire and presentation value.
    #[must_use]
    pub fn as_str(&self) -> &str {
        match self {
            Self::Information => "information",
            Self::Advisory => "advisory",
            Self::Custom(value) => value,
        }
    }
}

impl TryFrom<String> for NoticeRole {
    type Error = String;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::parse(value)
    }
}

impl From<NoticeRole> for String {
    fn from(role: NoticeRole) -> Self {
        role.as_str().to_owned()
    }
}
