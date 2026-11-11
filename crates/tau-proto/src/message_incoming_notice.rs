use serde::{Deserialize, Serialize};

#[cfg(test)]
mod tests;

/// Immutable local guidance associated with a publisher-authenticated endpoint.
///
/// Publishers must derive `scope` from their configured/authenticated endpoint,
/// never from a remote sender's self-reported identity. The harness namespaces
/// it by canonical publisher and renders the first nonempty notice per scope
/// in each recipient's selected context. It grants no additional authority.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "NoticeFields", into = "NoticeFields")]
pub struct MessageIncomingNotice {
    /// Publisher-local stable endpoint identity, bounded to 256 UTF-8 bytes.
    scope: String,
    /// Local advisory text, bounded to 64 KiB UTF-8.
    notice: crate::ContextNotice,
}

/// Wire fields validated together during deserialization.
#[derive(Serialize, Deserialize)]
struct NoticeFields {
    /// Stable publisher-local endpoint identity.
    scope: String,
    /// Configured local guidance, preserving explicit empty text.
    text: String,
    /// Optional rich producer content; historical text remains authoritative
    /// only when this field is absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    content: Option<crate::ContextNotice>,
}

impl MessageIncomingNotice {
    /// Validate an endpoint scope and its immutable local guidance snapshot.
    pub fn new(scope: String, text: String) -> Result<Self, String> {
        Self::from_notice(
            scope,
            crate::ContextNotice::builder(text)
                .role(crate::NoticeRole::Advisory)
                .build()?,
        )
    }

    /// Attach producer content to a publisher-authenticated endpoint scope.
    pub fn from_notice(scope: String, notice: crate::ContextNotice) -> Result<Self, String> {
        let notice = notice.build()?;
        if scope.is_empty() || scope.len() > 256 {
            return Err("incoming notice scope must contain 1 to 256 UTF-8 bytes".to_owned());
        }
        if notice.content_bytes() > crate::INTER_SESSION_NOTICE_MAX_BYTES {
            return Err("incoming notice exceeds the 64 KiB limit".to_owned());
        }
        Ok(Self { scope, notice })
    }

    /// Return the publisher-local authenticated endpoint scope.
    #[must_use]
    pub fn scope(&self) -> &str {
        &self.scope
    }

    /// Return the configured local guidance, which may be empty.
    #[must_use]
    pub fn text(&self) -> &str {
        self.notice.body()
    }

    /// Borrow the complete producer content without the authenticated scope.
    #[must_use]
    pub fn notice(&self) -> &crate::ContextNotice {
        &self.notice
    }

    /// Render local advisory guidance separately from the remote body, within
    /// the registered notice family. The deduplication scope stays
    /// internal rather than adding irrelevant identity metadata to the prompt.
    #[must_use]
    pub fn render(&self, publisher: &crate::MessagePublisherId) -> String {
        self.notice
            .render(&[
                (
                    "publisher",
                    crate::visible_escape_metadata(publisher.as_str()),
                ),
                ("authority", "advisory".to_owned()),
            ])
            .expect("incoming notice attributes follow the shared registry")
    }
}

impl TryFrom<NoticeFields> for MessageIncomingNotice {
    type Error = String;

    fn try_from(fields: NoticeFields) -> Result<Self, Self::Error> {
        match fields.content {
            Some(notice) => {
                if fields.text != notice.body() {
                    return Err("incoming notice text differs from producer content".to_owned());
                }
                Self::from_notice(fields.scope, notice)
            }
            None => Self::new(fields.scope, fields.text),
        }
    }
}

impl From<MessageIncomingNotice> for NoticeFields {
    fn from(notice: MessageIncomingNotice) -> Self {
        Self {
            scope: notice.scope,
            text: notice.notice.body().to_owned(),
            content: (notice.notice.notice_role() != &crate::NoticeRole::Advisory
                || !notice.notice.custom_attributes().is_empty())
            .then_some(notice.notice),
        }
    }
}
