//! One-pass semantic decoding with exact borrowed raw JSON projections.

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
    /// Exact terminal `output` value, when uniquely present.
    output: Option<Range<usize>>,
}

impl<'a> DecodedEvent<'a> {
    /// Decode one event and index raw sidecars without interpreting them again.
    pub(super) fn decode(raw: &'a str) -> Result<Self, serde_json::Error> {
        let value = Self::decode_value(raw)?;
        Self::from_value(raw, value)
    }

    /// Decode only the semantic event so transport-owned error classification
    /// can retain its historical precedence over sidecar validation.
    pub(super) fn decode_value(raw: &str) -> Result<Value, serde_json::Error> {
        #[cfg(test)]
        SEMANTIC_DECODES.set(SEMANTIC_DECODES.get() + 1);
        serde_json::from_str(raw)
    }

    /// Index exact sidecars around one semantic value decoded from `raw`.
    pub(super) fn from_value(raw: &'a str, value: Value) -> Result<Self, serde_json::Error> {
        let item_event = matches!(
            value["type"].as_str(),
            Some("response.output_item.added" | "response.output_item.done")
        );
        let terminal = matches!(
            value["type"].as_str(),
            Some("response.completed" | "response.done" | "response.incomplete")
        );
        if !item_event && !terminal {
            return Ok(Self {
                value,
                raw,
                item: None,
                output: None,
            });
        }
        #[cfg(test)]
        RAW_INDEX_SCANS.set(RAW_INDEX_SCANS.get() + 1);
        if item_event {
            let item = object_members(raw, &["item"])
                .map_err(raw_index_error)?
                .pop()
                .flatten();
            return Ok(Self {
                value,
                raw,
                item,
                output: None,
            });
        }
        let mut top = object_members(raw, &["response", "output"])
            .map_err(raw_index_error)?
            .into_iter();
        let response = top.next().flatten();
        let top_output = top.next().flatten();
        let nested_output = response
            .as_ref()
            .filter(|range| raw[(*range).clone()].trim() != "null")
            .map(|range| object_members(&raw[range.clone()], &["output"]))
            .transpose()
            .map_err(raw_index_error)?
            .and_then(|mut members| members.pop().flatten())
            .map(|range| {
                let base = response.as_ref().expect("nested output has response").start;
                (base + range.start)..(base + range.end)
            });
        Ok(Self {
            value,
            raw,
            item: None,
            output: nested_output.or(top_output),
        })
    }

    /// Return the semantic projection.
    pub(super) fn value(&self) -> &Value {
        &self.value
    }

    /// Return the exact top-level output item.
    pub(super) fn raw_item(&self) -> Option<&'a str> {
        self.item.as_ref().map(|range| &self.raw[range.clone()])
    }

    /// Return exact elements from the terminal output array.
    pub(super) fn raw_output_items(&self) -> Result<Option<Vec<&'a str>>, ()> {
        self.output
            .as_ref()
            .map(|range| {
                array_elements(&self.raw[range.clone()]).map(|elements| {
                    elements
                        .into_iter()
                        .map(|element| {
                            let base = range.start;
                            &self.raw[(base + element.start)..(base + element.end)]
                        })
                        .collect()
                })
            })
            .transpose()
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

fn raw_index_error(_: RawIndexError) -> serde_json::Error {
    <serde_json::Error as serde::de::Error>::custom("invalid raw event index")
}

fn object_members(raw: &str, targets: &[&str]) -> Result<Vec<Option<Range<usize>>>, RawIndexError> {
    let bytes = raw.as_bytes();
    let mut cursor = skip_ws(bytes, 0);
    if bytes.get(cursor) != Some(&b'{') {
        return Err(RawIndexError::Invalid);
    }
    cursor += 1;
    let mut found = vec![None; targets.len()];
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
        for (target, found) in targets.iter().zip(&mut found) {
            if json_key_matches(&raw[key_start..key_end], target)
                && found.replace(value_start..value_end).is_some()
            {
                return Err(RawIndexError::Duplicate);
            }
        }
        cursor = skip_ws(bytes, value_end);
        match bytes.get(cursor) {
            Some(b',') => cursor += 1,
            Some(b'}') => return Ok(found),
            _ => return Err(RawIndexError::Invalid),
        }
    }
}

fn array_elements(raw: &str) -> Result<Vec<Range<usize>>, ()> {
    let bytes = raw.as_bytes();
    let mut cursor = skip_ws(bytes, 0);
    if bytes.get(cursor) != Some(&b'[') {
        return Err(());
    }
    cursor += 1;
    let mut elements = Vec::new();
    loop {
        cursor = skip_ws(bytes, cursor);
        if bytes.get(cursor) == Some(&b']') {
            return Ok(elements);
        }
        let start = cursor;
        let end = value_end(bytes, cursor, 0).map_err(|_| ())?;
        elements.push(start..end);
        cursor = skip_ws(bytes, end);
        match bytes.get(cursor) {
            Some(b',') => cursor += 1,
            Some(b']') => return Ok(elements),
            _ => return Err(()),
        }
    }
}

#[cfg(test)]
mod tests;
