//! Detect consecutive identical completed Codex web actions within one
//! response.

use std::collections::HashSet;

use serde_json::{Map, Value};

use crate::common::LlmError;

/// Six distinct completed calls leave room for a few deliberate rechecks.
const REPEAT_LIMIT: u8 = 6;
/// If a response exceeds this history, stop comparing rather than forget IDs
/// and risk counting a repeated lifecycle notification as a new call.
const MAX_TRACKED_CALLS: usize = 1024;

/// Response-local guard. Digests remain private to this accumulator; the guard
/// never copies action targets into retained state or error text.
pub(crate) struct HostedActionGuard {
    /// Completed call identities already observed, or `None` after saturation.
    seen: Option<HashSet<CompletedCall>>,
    /// Distinct calls, not the number of aliases recorded for them.
    calls: usize,
    /// Current consecutive run: complete action digest and distinct call count.
    run: Option<(blake3::Hash, u8)>,
}

/// Hosted item IDs and client call IDs occupy different namespaces.
#[derive(Eq, Hash, PartialEq)]
enum CompletedCall {
    Hosted(blake3::Hash),
    Slot(usize),
    Local(blake3::Hash),
}

impl Default for HostedActionGuard {
    fn default() -> Self {
        Self {
            calls: 0,
            seen: Some(HashSet::new()),
            run: None,
        }
    }
}

impl HostedActionGuard {
    /// Synthetic compact history is not a live run of actions.
    pub(crate) fn disabled() -> Self {
        Self {
            seen: None,
            ..Self::default()
        }
    }

    /// Advance on a completed hosted item, never on start or intermediate
    /// status. Only explicit live output indices identify a call.
    pub(crate) fn complete(&mut self, item: &Value, slot: Option<usize>) -> Result<(), LlmError> {
        let id = nonempty_string(&item["id"])
            .map(|id| CompletedCall::Hosted(blake3::hash(id.as_bytes())));
        if id.is_none() && slot.is_none() {
            self.progress();
            return Ok(());
        }
        if !self.record_completion(id, slot) {
            return Ok(());
        }

        let Some(key) = action_key(&item["action"]) else {
            self.progress();
            return Ok(());
        };
        let count = match self.run {
            Some((last_key, count)) if last_key == key => count.saturating_add(1),
            _ => 1,
        };
        self.run = Some((key, count));
        if REPEAT_LIMIT <= count {
            return Err(LlmError::HostedActionLoop);
        }
        Ok(())
    }

    /// Reset on a new callable tool item, not on repeat notifications.
    pub(crate) fn complete_local_tool(&mut self, id: &str, name: &str) {
        if !name.trim().is_empty()
            && !id.trim().is_empty()
            && self.record_completion(
                Some(CompletedCall::Local(blake3::hash(id.as_bytes()))),
                None,
            )
        {
            self.progress();
        }
    }

    /// Break a run without forgetting the identity of earlier completions.
    pub(crate) fn progress(&mut self) {
        self.run = None;
    }

    fn record_completion(&mut self, id: Option<CompletedCall>, slot: Option<usize>) -> bool {
        let Some(seen) = &mut self.seen else {
            return false;
        };
        // Learn both aliases even on duplicates: later notifications may
        // omit either one. Bound conflicting aliases as well as logical calls.
        let new_id = id.is_none_or(|id| seen.insert(id));
        let new_slot = slot.is_none_or(|slot| seen.insert(CompletedCall::Slot(slot)));
        let new_call = new_id && new_slot;
        self.calls += usize::from(new_call);
        if self.calls > MAX_TRACKED_CALLS || seen.len() > 2 * MAX_TRACKED_CALLS {
            self.seen = None;
            self.progress();
            return false;
        }
        new_call
    }
}

fn action_key(action: &Value) -> Option<blake3::Hash> {
    let kind = action["type"].as_str()?;
    match kind {
        "search" => {}
        "open_page" if nonempty_string(&action["url"]).is_some() => {}
        "find_in_page"
            if nonempty_string(&action["url"]).is_some()
                && nonempty_string(&action["pattern"]).is_some() => {}
        _ => return None,
    }
    // Retain no result metadata in the key. In the Responses schema the
    // search's `sources` describes what came back, not what was requested.
    // Otherwise compare the full action, including all queries and options.
    let mut action: Map<String, Value> = action
        .as_object()?
        .iter()
        .filter(|(field, _)| kind != "search" || field.as_str() != "sources")
        .map(|(field, value)| (field.clone(), value.clone()))
        .collect();
    if kind == "search" {
        normalize_search_terms(&mut action)?;
    }
    let mut action = Value::Object(action);
    action.sort_all_objects();
    let mut hasher = blake3::Hasher::new();
    serde_json::to_writer(&mut hasher, &action).ok()?;
    Some(hasher.finalize())
}

fn normalize_search_terms(action: &mut Map<String, Value>) -> Option<()> {
    let query = match action.remove("query") {
        None | Some(Value::Null) => None,
        Some(query) if nonempty_string(&query).is_some() => Some(query),
        _ => return None,
    };
    match action.get("queries") {
        None | Some(Value::Null) => {
            action.insert("queries".to_owned(), Value::Array(vec![query?]));
        }
        Some(Value::Array(queries))
            if !queries.is_empty()
                && queries.iter().all(|query| nonempty_string(query).is_some()) =>
        {
            if let Some(query) = query
                && queries.as_slice() != std::slice::from_ref(&query)
            {
                // Both fields can carry distinct information. Preserve it.
                action.insert("query".to_owned(), query);
            }
        }
        _ => return None,
    }
    Some(())
}

fn nonempty_string(value: &Value) -> Option<&str> {
    value.as_str().filter(|value| !value.trim().is_empty())
}
