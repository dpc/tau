use std::ops::Deref;

use serde::{Deserialize, Serialize};

/// Maximum UTF-8 byte length of one configured inter-session notice.
pub const INTER_SESSION_NOTICE_MAX_BYTES: usize = 64 * 1024;

/// Validated advisory text attached to an inter-session message.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "NoticeWire", into = "NoticeWire")]
pub struct InterSessionNotice {
    /// Validated UTF-8 notice text, including an explicitly configured empty
    /// value. Keep optional attachments small in transcript entries.
    notice: Box<crate::ContextNotice>,
}

/// Preserve text-only configuration while retaining rich producer content.
#[derive(Serialize, Deserialize)]
#[serde(untagged)]
enum NoticeWire {
    /// Historical text-only configured guidance.
    Text(String),
    /// Shared producer content with descriptive metadata.
    Content(crate::ContextNotice),
}

impl InterSessionNotice {
    /// Validates and constructs one notice while preserving empty text.
    pub fn new(text: String) -> Result<Self, String> {
        Self::from_notice(
            crate::ContextNotice::builder(text)
                .role(crate::NoticeRole::Advisory)
                .build()?,
        )
    }

    /// Attach shared notice content to the existing configured-advice path.
    pub fn from_notice(notice: crate::ContextNotice) -> Result<Self, String> {
        let notice = notice.build()?;
        if notice.content_bytes() > INTER_SESSION_NOTICE_MAX_BYTES {
            return Err("inter-session notice exceeds the 64 KiB limit".to_owned());
        }
        Ok(Self {
            notice: Box::new(notice),
        })
    }

    /// Borrows the configured notice text.
    #[must_use]
    pub fn as_str(&self) -> &str {
        self.notice.body()
    }

    /// Borrow producer content independently of its configured source.
    #[must_use]
    pub fn notice(&self) -> &crate::ContextNotice {
        &self.notice
    }
}

impl AsRef<str> for InterSessionNotice {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl Deref for InterSessionNotice {
    type Target = str;

    fn deref(&self) -> &Self::Target {
        self.as_str()
    }
}

impl TryFrom<String> for InterSessionNotice {
    type Error = String;

    fn try_from(text: String) -> Result<Self, Self::Error> {
        Self::new(text)
    }
}

impl From<InterSessionNotice> for String {
    fn from(notice: InterSessionNotice) -> Self {
        notice.as_str().to_owned()
    }
}

impl TryFrom<NoticeWire> for InterSessionNotice {
    type Error = String;

    fn try_from(wire: NoticeWire) -> Result<Self, Self::Error> {
        match wire {
            NoticeWire::Text(text) => Self::new(text),
            NoticeWire::Content(notice) => Self::from_notice(notice),
        }
    }
}

impl From<InterSessionNotice> for NoticeWire {
    fn from(notice: InterSessionNotice) -> Self {
        if notice.notice.notice_role() == &crate::NoticeRole::Advisory
            && notice.notice.custom_attributes().is_empty()
        {
            Self::Text(notice.as_str().to_owned())
        } else {
            Self::Content(*notice.notice)
        }
    }
}

#[cfg(test)]
mod tests;
