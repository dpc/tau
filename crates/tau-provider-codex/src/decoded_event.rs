//! One-pass semantic decoding with an exact borrowed raw item projection.

use std::ops::Range;

use serde_json::Value;
use tau_provider::json_span::{RawIndexError, json_key_matches, skip_ws, string_end, value_end};

#[cfg(test)]
thread_local! {
    static SEMANTIC_DECODES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static RAW_INDEX_SCANS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// One decoded provider event and the exact raw spans needed for replay.
pub(super) struct DecodedEvent<'a> {
    /// Semantic event projection shared by every consumer.
    value: Value,
    /// Original provider bytes.
    raw: &'a str,
    /// Exact top-level `item` value, when uniquely present.
    item: Option<Range<usize>>,
}

impl<'a> DecodedEvent<'a> {
    /// Decode one event and index raw sidecars without interpreting them again.
    pub(super) fn decode(raw: &'a str) -> Result<Self, serde_json::Error> {
        #[cfg(test)]
        SEMANTIC_DECODES.set(SEMANTIC_DECODES.get() + 1);
        let value = serde_json::from_str(raw)?;
        #[cfg(test)]
        RAW_INDEX_SCANS.set(RAW_INDEX_SCANS.get() + 1);
        // The previous best-effort `RawValue` projection omitted the sidecar
        // when `item` was duplicated, while the semantic `Value` kept the last
        // member. Preserve that split behavior.
        let item = object_member(raw, "item").unwrap_or(None);
        Ok(Self { value, raw, item })
    }

    /// Return the semantic projection.
    pub(super) fn value(&self) -> &Value {
        &self.value
    }

    /// Return the exact top-level output item.
    pub(super) fn raw_item(&self) -> Option<&'a str> {
        self.item.as_ref().map(|range| &self.raw[range.clone()])
    }
}

/// Reset per-thread decode counters for production-callpath tests.
#[cfg(test)]
pub(super) fn reset_test_counts() {
    SEMANTIC_DECODES.set(0);
    RAW_INDEX_SCANS.set(0);
}

/// Return per-thread semantic-decode and raw-index counts.
#[cfg(test)]
pub(super) fn test_counts() -> (usize, usize) {
    (SEMANTIC_DECODES.get(), RAW_INDEX_SCANS.get())
}

/// Speculatively select a unique top-level type without decoding a JSON tree.
/// Malformed input can pass the index; the diagnostic consumer must validate
/// it.
pub(crate) fn has_raw_event_type(raw: &str, expected: &str) -> bool {
    object_member(raw, "type")
        .ok()
        .flatten()
        .is_some_and(|range| {
            let value = &raw[range];
            value.starts_with('"') && value.ends_with('"') && json_key_matches(value, expected)
        })
}

fn object_member(raw: &str, target: &str) -> Result<Option<Range<usize>>, RawIndexError> {
    let bytes = raw.as_bytes();
    let mut cursor = skip_ws(bytes, 0);
    if bytes.get(cursor) != Some(&b'{') {
        return Ok(None);
    }
    cursor += 1;
    let mut found = None;
    loop {
        cursor = skip_ws(bytes, cursor);
        if bytes.get(cursor) == Some(&b'}') {
            return Ok(found);
        }
        let key_start = cursor;
        let key_end = string_end(bytes, cursor)?;
        cursor = skip_ws(bytes, key_end);
        if bytes.get(cursor) != Some(&b':') {
            return Err(RawIndexError::Invalid);
        }
        cursor = skip_ws(bytes, cursor + 1);
        let value_start = cursor;
        let value_end = value_end(bytes, cursor, 0)?;
        if json_key_matches(&raw[key_start..key_end], target)
            && found.replace(value_start..value_end).is_some()
        {
            return Err(RawIndexError::Duplicate);
        }
        cursor = skip_ws(bytes, value_end);
        match bytes.get(cursor) {
            Some(b',') => cursor += 1,
            Some(b'}') => return Ok(found),
            _ => return Err(RawIndexError::Invalid),
        }
    }
}

#[cfg(test)]
mod tests;
