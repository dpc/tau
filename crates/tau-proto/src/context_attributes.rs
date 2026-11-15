//! Validated, descriptive producer attributes shared by messages and notices.

use std::collections::BTreeMap;
use std::fmt;

use serde::de::{Error as _, MapAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};

/// Ordinary presentation attributes, never routing or provenance authority.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize)]
#[serde(transparent)]
pub struct ContextAttributes {
    /// Validated names and their unescaped semantic values.
    values: BTreeMap<String, String>,
}

impl ContextAttributes {
    /// Insert a nonstandard attribute, rejecting duplicate or reserved names.
    pub fn insert(
        &mut self,
        name: impl Into<String>,
        value: impl Into<String>,
    ) -> Result<(), String> {
        let name = name.into();
        validate_name(&name)?;
        if self.values.contains_key(&name) {
            return Err(format!("duplicate context attribute `{name}`"));
        }
        self.values.insert(name, value.into());
        Ok(())
    }

    /// Iterate over semantic values in deterministic name order.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &str)> {
        self.values
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_str()))
    }

    /// Return whether the producer supplied no custom attributes.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.values.is_empty()
    }
}

/// Keep producer metadata from impersonating standard fields or outer identity.
fn validate_name(name: &str) -> Result<(), String> {
    let mut bytes = name.bytes();
    let valid = name.len() <= 64
        && bytes
            .next()
            .is_some_and(|byte| byte.is_ascii_alphabetic() || byte == b'_')
        && bytes.all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'));
    let reserved = matches!(
        name,
        "time"
            | "body"
            | "text"
            | "role"
            | "sender"
            | "conversation"
            | "links"
            | "reply_context"
            | "mentions"
            | "attributes"
            | "publisher"
            | "authority"
            | "origin"
            | "source"
            | "target"
            | "content_trust"
            | "sender_session"
            | "sender_session_id"
            | "publisher_extension_id"
            | "agent_id"
            | "peer_review"
            | "cli_origin"
            | "capability"
            | "scope"
            | "sender_agent"
            | "sender_id"
            | "recipient"
            | "recipient_id"
            | "recipient_ref"
            | "recipient_display"
            | "sender_ref"
            | "sender_display"
            | "sender_auth"
            | "sender_trust"
            | "message_ref"
            | "message_ref_publisher"
            | "message_id"
            | "event"
            | "root_id"
            | "previous_id"
            | "reply_to_id"
            | "reply_relation"
            | "reply_to"
            | "reply_to_publisher"
            | "reply_mode"
            | "reaction"
    );
    if !valid || reserved {
        return Err(format!("invalid or reserved context attribute `{name}`"));
    }
    Ok(())
}

impl<'de> Deserialize<'de> for ContextAttributes {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        /// Validate each entry before map insertion, including duplicate wire
        /// keys.
        struct AttributesVisitor;
        impl<'de> Visitor<'de> for AttributesVisitor {
            type Value = ContextAttributes;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a map of nonstandard context attributes")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut attributes = ContextAttributes::default();
                while let Some((name, value)) = map.next_entry::<String, String>()? {
                    attributes.insert(name, value).map_err(A::Error::custom)?;
                }
                Ok(attributes)
            }
        }
        deserializer.deserialize_map(AttributesVisitor)
    }
}
