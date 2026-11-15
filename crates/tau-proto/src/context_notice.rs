use serde::{Deserialize, Serialize};

use crate::{ContextAttributes, NoticeRole};

/// Producer-owned notice content, independent of source, scope and delivery.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ContextNotice {
    /// Plain notice text, without an outer envelope.
    body: String,
    /// Descriptive purpose, not authority or UI severity.
    #[serde(default)]
    role: NoticeRole,
    /// Nonstandard presentation metadata with validated names.
    #[serde(default, skip_serializing_if = "ContextAttributes::is_empty")]
    attributes: ContextAttributes,
}

impl ContextNotice {
    /// Start an informational notice with no custom metadata.
    #[must_use]
    pub fn builder(body: impl Into<String>) -> Self {
        Self {
            body: body.into(),
            role: NoticeRole::Information,
            attributes: ContextAttributes::default(),
        }
    }

    /// Select a descriptive purpose without changing source authority.
    #[must_use]
    pub fn role(mut self, role: NoticeRole) -> Self {
        self.role = role;
        self
    }

    /// Add a nonstandard presentation attribute, rejecting collisions.
    pub fn custom_attribute(
        mut self,
        name: impl Into<String>,
        value: impl Into<String>,
    ) -> Result<Self, String> {
        self.attributes.insert(name, value)?;
        Ok(self)
    }

    /// Validate the role and finish construction.
    pub fn build(mut self) -> Result<Self, String> {
        self.role = NoticeRole::parse(self.role.as_str())?;
        Ok(self)
    }

    /// Borrow the unframed body.
    #[must_use]
    pub fn body(&self) -> &str {
        &self.body
    }

    /// Borrow the descriptive role.
    #[must_use]
    pub fn notice_role(&self) -> &NoticeRole {
        &self.role
    }

    /// Borrow the nonstandard presentation attributes.
    #[must_use]
    pub fn custom_attributes(&self) -> &ContextAttributes {
        &self.attributes
    }

    /// Count all content for the surrounding notice attachment's byte limit.
    #[must_use]
    pub fn content_bytes(&self) -> usize {
        if self.role == NoticeRole::Advisory && self.attributes.is_empty() {
            self.body.len()
        } else {
            serde_json::to_vec(self)
                .expect("notice content is JSON-serializable")
                .len()
        }
    }

    /// Frame notice content after its owner supplies authenticated source
    /// metadata.
    ///
    /// Source fields follow the registered notice order. The role describes the
    /// content only; choosing `Advisory` does not supply an authority
    /// attribute.
    pub fn render(
        &self,
        source: &[(&str, String)],
    ) -> Result<String, crate::PayloadEnvelopeRenderError> {
        let mut attributes = source.to_vec();
        attributes.push(("role", crate::visible_escape_metadata(self.role.as_str())));
        crate::NOTICE_PAYLOAD_ENVELOPE.render_attributed_with_custom(
            &attributes,
            &self.attributes,
            &self.body,
        )
    }

    /// Render advisory content at its owning delivery's admission time.
    pub fn render_at(
        &self,
        time: crate::UnixMicros,
        source: &[(&str, String)],
    ) -> Result<String, crate::PayloadEnvelopeRenderError> {
        self.render(source)
            .map(|text| crate::NOTICE_PAYLOAD_ENVELOPE.with_time(text, time))
    }
}
