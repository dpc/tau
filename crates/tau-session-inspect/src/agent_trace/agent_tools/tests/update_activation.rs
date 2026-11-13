//! Accepted output updates carry their own exact call ownership, not a
//! terminal.

use super::*;

/// Build a dispatched shell update with another item and a reused display ID so
/// ownership checks cannot accidentally rely on either display IDs or dispatch.
fn update_activation_facts(source_call: ToolCallRef) -> Vec<Fact> {
    let mut declared = declaration("agent-a", 1, 0, "shell");
    let Event::ProviderResponseFinished(response) = &mut declared.event else {
        unreachable!();
    };
    let ContextItem::ToolCall(item) = &mut response.output_items[0] else {
        unreachable!();
    };
    item.name = tau_proto::ToolName::new("shell");
    response.output_items.push(response.output_items[0].clone());
    vec![
        declared,
        declaration("agent-a", 2, 1, "shell"),
        declaration("agent-a", 3, 2, "other"),
        fact(
            "agent-a",
            4,
            3,
            4,
            Event::AgentToolDispatchObserved(tau_proto::AgentToolDispatchObserved {
                call: call(1),
            }),
        ),
        fact(
            "agent-a",
            5,
            4,
            5,
            Event::ToolOutputUpdated(tau_proto::ToolOutputUpdate {
                call: call(1),
                output: tau_proto::ToolOutputReport {
                    call_id: "shell".into(),
                    tool_name: tau_proto::ToolName::new("shell"),
                    sequence: 0,
                    text: "partial output".into(),
                    omitted_bytes: 0,
                },
            }),
        ),
        fact(
            "agent-a",
            6,
            5,
            6,
            Event::AgentActivationQueued(tau_proto::AgentActivationQueued {
                kind: tau_proto::ActivationKind::BackgroundCompletion,
                source_observation: Some(id(5)),
                source_call: Some(source_call),
            }),
        ),
    ]
}

/// Compact exports must resolve an accepted partial update without inventing a
/// canonical terminal or requiring a terminal classification that cannot exist.
#[test]
fn accepted_update_activation_resolves_exact_source() {
    for mode in [
        path_super_super::AgentTraceMode::Lite,
        path_super_super::AgentTraceMode::Full,
    ] {
        let records = project_facts(update_activation_facts(call(1)), mode)
            .expect("accepted update must export");
        let activation = records
            .iter()
            .map(|record| serde_json::to_value(record).expect("record JSON"))
            .find(|record| record["record_type"] == "activation")
            .expect("activation");
        assert_eq!(activation["source_resolution"], "resolved");
        assert_eq!(activation["source_observation"], serde_json::json!(id(5)));
        assert_eq!(activation["source_call"], serde_json::json!(call(1)));
        assert_eq!(activation["completion_to_activation_queue_us"], 1);
    }
}

/// Updates must reject a different call, a reused display ID from another
/// declaration, and a different item within the same declaration.
#[test]
fn update_activation_rejects_wrong_call_declaration_and_item() {
    for source_call in [
        call(3),
        call(2),
        ToolCallRef {
            declaration: id(1),
            item_index: 1,
        },
    ] {
        assert_projection_error(update_activation_facts(source_call), "does not own call");
    }
}
