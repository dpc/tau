//! Reject duplicate keys at every depth so callers cannot read a different
//! object than the validator did.

mod numbers;
use std::fmt;

use serde::Deserialize;
use serde::de::{self, MapAccess, SeqAccess, Visitor};
use serde_json::Value;

/// Parse the entire document, reporting locations without quoting its payload.
pub(super) fn parse(source: &str) -> Result<Value, String> {
    let parsed = serde_json::from_str::<Unique>(source)
        .map(|value| value.0)
        .map_err(|error| {
            format!(
                "invalid JSON at line {}, column {}",
                error.line(),
                error.column()
            )
        })?;
    numbers::check(source)?;
    Ok(parsed)
}

struct Unique(Value);

impl<'de> Deserialize<'de> for Unique {
    fn deserialize<D: de::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(UniqueVisitor).map(Self)
    }
}

struct UniqueVisitor;

impl<'de> Visitor<'de> for UniqueVisitor {
    type Value = Value;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a JSON value with unique object keys")
    }

    fn visit_map<M: MapAccess<'de>>(self, mut input: M) -> Result<Value, M::Error> {
        let mut object = serde_json::Map::new();
        while let Some(key) = input.next_key::<String>()? {
            if object.contains_key(&key) {
                return Err(de::Error::custom("duplicate object key"));
            }
            object.insert(key, input.next_value::<Unique>()?.0);
        }
        // jsonschema-value 0.59 compares objects in iteration order, and
        // serde_toon_format enables serde_json's preserve_order feature.
        object.sort_keys();
        Ok(Value::Object(object))
    }

    fn visit_seq<S: SeqAccess<'de>>(self, mut input: S) -> Result<Value, S::Error> {
        let mut array = Vec::new();
        while let Some(value) = input.next_element::<Unique>()? {
            array.push(value.0);
        }
        Ok(Value::Array(array))
    }

    fn visit_unit<E>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }
    fn visit_bool<E>(self, value: bool) -> Result<Value, E> {
        Ok(value.into())
    }
    fn visit_str<E>(self, value: &str) -> Result<Value, E> {
        Ok(value.into())
    }
    fn visit_i64<E>(self, value: i64) -> Result<Value, E> {
        Ok(value.into())
    }
    fn visit_u64<E>(self, value: u64) -> Result<Value, E> {
        Ok(value.into())
    }
    fn visit_f64<E>(self, value: f64) -> Result<Value, E> {
        Ok(value.into())
    }
}
