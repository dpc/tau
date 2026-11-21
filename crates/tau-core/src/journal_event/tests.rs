use serde_json::{Value, json};
use tau_proto::{CborValue, Event, PreparedImageStorage};

use crate::{PersistedAgentEvent, PersistedSessionEvent};

const KEY: &str = "0123456789abcdef01234567";

fn cbor(value: &impl serde::Serialize) -> Vec<u8> {
    let mut bytes = Vec::new();
    ciborium::into_writer(value, &mut bytes).expect("encode fixture");
    bytes
}

fn locator() -> Value {
    json!({"transaction_id": "tx", "key": KEY})
}

fn archive_ready() -> Value {
    json!({
        "event": "agent.compaction_archive_ready",
        "payload": {"agent_id": "agent", "artifact": locator()},
    })
}

fn prompt_started() -> Value {
    json!({
        "event": "agent.prompt_started",
        "payload": {
            "compaction_recall_artifact": locator(),
            "agent_prompt_id": "prompt",
            "agent_id": "agent",
            "session_id": "session",
            "model": "provider/model",
            "operation": "inference",
        },
    })
}

fn tool_started() -> CborValue {
    let mut event = CborValue::serialized(&json!({
        "event": "tool.started",
        "payload": {
            "call_id": "call",
            "tool_name": "example",
            "arguments": null,
            "agent_id": "agent",
            "invocation_policy": {"prepared_image_storage": "artifact"},
        },
    }))
    .expect("fixture value");
    let payload = super::field_mut(&mut event, "payload").expect("payload");
    *super::field_mut(payload, "arguments").expect("arguments") = tool_arguments();
    event
}

fn tool_arguments() -> CborValue {
    CborValue::Map(vec![
        (
            CborValue::Text("compaction_recall_artifact".into()),
            CborValue::Text("  <tau-artifact:0123456789abcdef01234567>\n".into()),
        ),
        (
            CborValue::Text("artifact".into()),
            CborValue::Tag(700, Box::new(CborValue::Bytes(vec![0, 255, 42]))),
        ),
    ])
}

#[derive(serde::Serialize)]
struct OldAgentRecord<T> {
    observation_id: tau_proto::ObservationId,
    seq: u64,
    source: Option<()>,
    event: T,
    parent: crate::AgentEventParent,
}

fn agent_record(event: impl serde::Serialize) -> Vec<u8> {
    cbor(&OldAgentRecord {
        observation_id: tau_proto::ObservationId::from_bytes([7; 16]),
        seq: 0,
        source: None,
        event,
        parent: crate::AgentEventParent::InheritHead,
    })
}

#[test]
fn unmarked_agent_record_reads_both_archive_locators_without_wire_alias() {
    let old_ready = archive_ready();
    let old_prompt = prompt_started();
    let ready: PersistedAgentEvent =
        ciborium::from_reader(agent_record(&old_ready).as_slice()).expect("legacy ready record");
    let prompt: PersistedAgentEvent =
        ciborium::from_reader(agent_record(&old_prompt).as_slice()).expect("legacy prompt record");
    let Event::AgentCompactionArchiveReady(ready) = ready.event else {
        panic!("archive ready");
    };
    let Event::AgentPromptStarted(prompt) = prompt.event else {
        panic!("prompt started");
    };
    assert_eq!(ready.blob.key.as_str(), KEY);
    assert_eq!(prompt.compaction_recall_blob.as_ref(), Some(&ready.blob));

    assert!(ciborium::from_reader::<Event, _>(cbor(&old_ready).as_slice()).is_err());
    let Event::AgentPromptStarted(wire_prompt) =
        ciborium::from_reader::<Event, _>(cbor(&old_prompt).as_slice()).expect("wire prompt")
    else {
        panic!("wire prompt started");
    };
    assert!(wire_prompt.compaction_recall_blob.is_none());
}

#[test]
fn restore_records_read_legacy_tool_storage_without_touching_tool_arguments() {
    let old = tool_started();
    let mut envelope = CborValue::serialized(&json!({
        "seq": 0,
        "source": null,
        "event": null,
    }))
    .expect("restore record");
    *super::field_mut(&mut envelope, "event").expect("event") = old.clone();
    let session: PersistedSessionEvent =
        ciborium::from_reader(cbor(&envelope).as_slice()).expect("legacy session tool record");
    let agent: PersistedAgentEvent =
        ciborium::from_reader(agent_record(&old).as_slice()).expect("legacy agent tool record");
    assert_eq!(session.event, agent.event);
    let Event::ToolStarted(started) = &session.event else {
        panic!("tool started");
    };
    assert_eq!(
        started.invocation_policy.prepared_image_storage,
        PreparedImageStorage::Blob
    );
    assert_eq!(started.arguments, tool_arguments());
    assert!(ciborium::from_reader::<Event, _>(cbor(&old).as_slice()).is_err());
    let canonical: PersistedSessionEvent =
        ciborium::from_reader(cbor(&session).as_slice()).expect("new journal encoding");
    assert_eq!(canonical, session);
    assert!(ciborium::from_reader::<Event, _>(cbor(&session.event).as_slice()).is_ok());
}

#[test]
fn mixed_legacy_and_canonical_locator_fields_are_rejected() {
    let mut ready = archive_ready();
    ready["payload"]["blob"] = locator();
    let mut prompt = prompt_started();
    prompt["payload"]["compaction_recall_blob"] = Value::Null;
    for event in [ready, prompt] {
        assert!(
            ciborium::from_reader::<PersistedAgentEvent, _>(agent_record(event).as_slice())
                .is_err()
        );
    }
}

#[test]
fn ordinary_events_stream_unmodified_and_old_envelopes_may_be_payload_first() {
    let ordinary = json!({
        "event": "agent.display_name_set",
        "payload": {"agent_id": "agent", "display_name": "artifact <tau-artifact:literal>"},
    });
    let expected: Event =
        ciborium::from_reader(cbor(&ordinary).as_slice()).expect("ordinary event");
    let record: PersistedAgentEvent =
        ciborium::from_reader(agent_record(ordinary).as_slice()).expect("ordinary record");
    assert_eq!(record.event, expected);

    let mut old = CborValue::serialized(&archive_ready()).expect("old event value");
    old.as_map_mut().expect("event envelope").reverse();
    assert!(ciborium::from_reader::<PersistedAgentEvent, _>(agent_record(old).as_slice()).is_ok());
}
