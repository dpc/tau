//! Reconstruct receipt consumption from canonical journal entries only.

use std::collections::{HashMap, HashSet};

use tau_core::{AgentTree, BackgroundToolCallState, BackgroundToolCompletion, PersistedAgentEvent};
use tau_proto::{
    CborValue, ContextItem, Event, MAX_WAIT_ALL_MEMBERS, NodeId, ToolCallId, ToolCallRef,
    ToolCompletionOutcome,
};

/// Return the restored background calls that a published wait already
/// collected.
pub(super) fn consumed_background_calls<'a>(
    tree: &AgentTree,
    head: Option<NodeId>,
    events: impl Iterator<Item = &'a PersistedAgentEvent> + Clone,
    states: &[BackgroundToolCallState],
) -> HashSet<ToolCallId> {
    if !states.iter().any(|state| state.completion.is_some()) {
        return HashSet::new();
    }

    let branch: HashSet<_> = tree.branch_node_ids_from(head).into_iter().collect();
    let mut declarations = HashSet::new();
    let mut reused_ids = HashSet::new();
    let mut selected_calls = HashMap::new();
    for entry in events.clone() {
        let Event::ProviderResponseFinished(response) = &entry.event else {
            continue;
        };
        let selected = tree
            .assistant_response_node_for_durable_event_seq(entry.seq)
            .is_some_and(|node| branch.contains(&node));
        for (index, item) in response.output_items.iter().enumerate() {
            let ContextItem::ToolCall(call) = item else {
                continue;
            };
            if !declarations.insert(&call.call_id) {
                reused_ids.insert(&call.call_id);
            }
            if selected && let Ok(item_index) = u32::try_from(index) {
                selected_calls.insert(
                    ToolCallRef {
                        declaration: entry.observation_id,
                        item_index,
                    },
                    &call.call_id,
                );
            }
        }
    }

    // A receipt names a display ID, not a declaration. Leave reused IDs
    // collectible, even if only one occurrence is on the selected branch.
    let candidates: HashMap<_, _> = states
        .iter()
        .filter_map(|state| {
            let id = &state.placeholder.call_id;
            if reused_ids.contains(id) {
                return None;
            }
            let outcome = match state.completion.as_ref()? {
                BackgroundToolCompletion::Result(_) => ToolCompletionOutcome::Completed,
                BackgroundToolCompletion::Error(error) => error.outcome.into(),
            };
            Some((state.terminal_observation?, (id, outcome)))
        })
        .collect();

    let mut completed = HashMap::new();
    let mut native_waits = HashSet::new();
    let mut consumed = HashSet::new();
    for entry in events {
        if let Some(&(id, outcome)) = candidates.get(&entry.observation_id) {
            completed.insert(id.as_str(), (id, outcome));
        }
        if let Event::AgentToolWaitObserved(observed) = &entry.event
            && let Some(&id) = selected_calls.get(&observed.wait_call)
        {
            // A visible name can alias an extension tool. This observation
            // identifies the native invocation; only its final result can
            // prove consumption.
            native_waits.insert(id);
        }
        let Event::ProviderToolResult(result) = &entry.event else {
            continue;
        };
        if result.kind != tau_proto::ToolResultKind::Final
            || !native_waits.contains(&result.call_id)
            || reused_ids.contains(&result.call_id)
        {
            continue;
        }
        // A successful member of a parallel tool round can be durable even
        // when another member still prevents the aggregate node from forming.
        let selected_terminal = tree
            .terminal_tool_result_node_id(&result.call_id)
            .is_some_and(|node| branch.contains(&node))
            || tree.pending_terminal_tool_result(&result.call_id).is_some();
        if selected_terminal && let Some(members) = receipt_members(&result.result) {
            consumed.extend(members.into_iter().filter_map(|(cause, outcome)| {
                let &(id, expected) = completed.get(cause)?;
                (outcome == expected.as_str()).then(|| id.clone())
            }));
        }
    }
    consumed
}

fn receipt_members(result: &CborValue) -> Option<Vec<(&str, &str)>> {
    let CborValue::Map(fields) = result else {
        return None;
    };
    let members = match fields.as_slice() {
        [(CborValue::Text(key), CborValue::Array(members))]
            if key == "results" && (1..=MAX_WAIT_ALL_MEMBERS).contains(&members.len()) =>
        {
            members.as_slice()
        }
        _ => std::slice::from_ref(result),
    };
    members.iter().map(completion_receipt).collect()
}

fn completion_receipt(value: &CborValue) -> Option<(&str, &str)> {
    let CborValue::Map(fields) = value else {
        return None;
    };
    let [
        (CborValue::Text(a), CborValue::Text(x)),
        (CborValue::Text(b), CborValue::Text(y)),
    ] = fields.as_slice()
    else {
        return None;
    };
    let (cause, outcome) = match (a.as_str(), b.as_str()) {
        ("cause", "outcome") => (x.as_str(), y.as_str()),
        ("outcome", "cause") => (y.as_str(), x.as_str()),
        _ => return None,
    };
    matches!(outcome, "completed" | "error" | "canceled").then_some((cause, outcome))
}
