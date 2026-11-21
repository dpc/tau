//! Private read compatibility for renamed fields in unmarked journals.
//!
//! The public event codec remains strict. This does not decide which journals
//! may be opened, bypass their provenance checks, or rewrite their frames.

use std::fmt;

use serde::de::value::{MapAccessDeserializer, StringDeserializer};
use serde::de::{DeserializeSeed, Error, MapAccess, Visitor};
use serde::{Deserialize, Deserializer};
use tau_proto::{CborValue, Event};

/// Decode the event field of an already admitted agent or session record.
pub(super) fn deserialize<'de, D: Deserializer<'de>>(decoder: D) -> Result<Event, D::Error> {
    decoder.deserialize_map(JournalEventVisitor)
}

struct JournalEventVisitor;

impl<'de> Visitor<'de> for JournalEventVisitor {
    type Value = Event;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a persisted event")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut input: A) -> Result<Event, A::Error> {
        let first_key = input.next_key::<String>()?;
        if first_key.as_deref() != Some("event") {
            // The writer puts the tag first; tolerate an otherwise valid map
            // with a different order without guessing its payload type.
            return deserialize_buffered(PrefixedMap {
                first_key,
                event_tag: None,
                input,
            });
        }
        let event_tag = input.next_value::<String>()?;
        let needs_legacy_read = matches!(
            event_tag.as_str(),
            "agent.compaction_archive_ready" | "agent.prompt_started" | "tool.started"
        );
        let prefixed = PrefixedMap {
            first_key,
            event_tag: Some(event_tag),
            input,
        };
        if needs_legacy_read {
            deserialize_buffered(prefixed)
        } else {
            // Small, bounded lookahead; large provider/user payloads and all
            // other event types go straight to the ordinary typed decoder.
            Event::deserialize(MapAccessDeserializer::new(prefixed))
        }
    }
}

/// Replays the key and, if read, the corresponding event tag for normal serde.
struct PrefixedMap<A> {
    first_key: Option<String>,
    event_tag: Option<String>,
    input: A,
}

impl<'de, A: MapAccess<'de>> MapAccess<'de> for PrefixedMap<A> {
    type Error = A::Error;

    fn next_key_seed<K: DeserializeSeed<'de>>(
        &mut self,
        seed: K,
    ) -> Result<Option<K::Value>, A::Error> {
        match self.first_key.take() {
            Some(key) => seed
                .deserialize(StringDeserializer::<A::Error>::new(key))
                .map(Some),
            None => self.input.next_key_seed(seed),
        }
    }

    fn next_value_seed<V: DeserializeSeed<'de>>(&mut self, seed: V) -> Result<V::Value, A::Error> {
        match self.event_tag.take() {
            Some(tag) => seed.deserialize(StringDeserializer::<A::Error>::new(tag)),
            None => self.input.next_value_seed(seed),
        }
    }
}

fn deserialize_buffered<'de, A: MapAccess<'de>>(input: A) -> Result<Event, A::Error> {
    let mut event = CborValue::deserialize(MapAccessDeserializer::new(input))?;
    let tag = tau_proto::cbor_text_field(&event, "event");
    if let Some(payload) = field_mut(&mut event, "payload") {
        match tag.as_deref() {
            Some("agent.compaction_archive_ready") => rename_field(payload, "artifact", "blob"),
            Some("agent.prompt_started") => {
                rename_field(
                    payload,
                    "compaction_recall_artifact",
                    "compaction_recall_blob",
                );
            }
            Some("tool.started") => {
                if let Some(storage) = field_mut(payload, "invocation_policy")
                    .and_then(|policy| field_mut(policy, "prepared_image_storage"))
                    && storage.as_text() == Some("artifact")
                {
                    *storage = CborValue::Text("blob".to_owned());
                }
            }
            _ => {}
        }
    }
    event.deserialized().map_err(A::Error::custom)
}

fn field_mut<'a>(value: &'a mut CborValue, field: &str) -> Option<&'a mut CborValue> {
    value
        .as_map_mut()?
        .iter_mut()
        .find_map(|(key, value)| (key.as_text() == Some(field)).then_some(value))
}

fn rename_field(value: &mut CborValue, old: &str, new: &str) {
    if let Some(entries) = value.as_map_mut() {
        for (key, _) in entries {
            if key.as_text() == Some(old) {
                // Keep duplicates as duplicates. The typed decoder rejects
                // old+new and repeated keys rather than choosing a value.
                *key = CborValue::Text(new.to_owned());
            }
        }
    }
}

#[cfg(test)]
mod tests;
