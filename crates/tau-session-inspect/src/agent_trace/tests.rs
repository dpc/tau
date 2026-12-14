use std::io as path_std_io;
#[cfg(target_os = "linux")]
use std::os::fd::AsRawFd as _;
#[cfg(target_os = "linux")]
use std::os::unix::fs::MetadataExt as _;

use tau_core::{AgentEventParent, AgentStore, PersistedEventSource};
use tau_proto::{
    AgentCreator, AgentId, AgentStarted, CborValue, ContextItem, Event, ExtensionName,
    ObservationId, ToolCallRef, UnixMicros,
};

use super::*;

/// A trace with no virtual calls still emits one strict TOON document with an
/// explicit empty counted array.
#[test]
fn compact_toon_frames_zero_calls() {
    let (root, _native) = prepare_fixture();
    let mut toon = prepare_agent_trace(
        root.path(),
        &AgentId::parse("agent-stage").expect("agent id"),
        DescendantSelection::RootOnly,
        AgentTraceFormat::AgentToolsToon(AgentTraceMode::Lite),
    )
    .expect("TOON trace");
    let mut bytes = Vec::new();
    toon.copy_to(&mut bytes).expect("copy TOON");
    let text = String::from_utf8(bytes).expect("UTF-8 TOON");
    let decoded: serde_json::Value = serde_toon::from_str(&text).expect("strict TOON");

    assert!(text.contains("items[0]:"));
    assert_eq!(decoded["items"], serde_json::json!([]));
}

fn prepare_fixture() -> (tempfile::TempDir, PreparedAgentTrace) {
    let root = tempfile::tempdir().expect("state root");
    let agent_id = AgentId::parse("agent-stage").expect("agent id");
    let mut store = AgentStore::open_fixture(root.path()).expect("store");
    store
        .append_agent_event_at(
            agent_id.as_str(),
            Some(PersistedEventSource::Extension(
                ExtensionName::parse("trace-publisher").expect("extension name"),
            )),
            AgentEventParent::InheritHead,
            Event::AgentStarted(AgentStarted {
                agent_id: agent_id.clone(),
                creator: Some(AgentCreator::User),
                parent_agent: None,
                role: "test".to_owned(),
                display_name: None,
                metadata: Vec::new(),
                ephemeral: false,
            }),
            UnixMicros::new(1),
        )
        .expect("creation");
    drop(store);
    let prepared = prepare_agent_trace(
        root.path(),
        &agent_id,
        DescendantSelection::RootOnly,
        AgentTraceFormat::TauJsonl,
    )
    .expect("prepared trace");
    (root, prepared)
}

/// Native persisted-event export must expose the exact observation identity
/// decoded from the durable envelope.
#[test]
fn native_occurrence_exposes_canonical_observation_id() {
    let (root, mut prepared) = prepare_fixture();
    let durable_id = AgentStore::open(root.path())
        .expect("read durable fixture")
        .agent_events("agent-stage")
        .expect("read durable events")
        .first()
        .expect("creation event")
        .observation_id
        .to_string();
    let mut bytes = Vec::new();
    prepared.copy_to(&mut bytes).expect("copy trace");
    let lines = std::str::from_utf8(&bytes)
        .expect("UTF-8")
        .lines()
        .collect::<Vec<_>>();
    let occurrence: serde_json::Value =
        serde_json::from_str(lines.get(1).expect("event line")).expect("JSON event");
    assert_eq!(
        occurrence["observation_id"]
            .as_str()
            .expect("observation id string"),
        durable_id,
        "native projection must preserve the durable observation identity"
    );
    assert_eq!(
        occurrence["source"],
        serde_json::json!({"extension": "trace-publisher"})
    );
}

/// Store-backed native and OTLP exports must retain the journal's nondefault
/// inference-placement marker without adding a field to commit-order records.
#[test]
fn native_and_otlp_occurrences_preserve_persisted_fold_semantics() {
    let (root, _native) = prepare_fixture();
    let agent_id = AgentId::parse("agent-stage").expect("agent id");
    let mut store = AgentStore::open_fixture(root.path()).expect("store");
    store
        .append_agent_event(
            agent_id.as_str(),
            None,
            Event::AgentUserMessageInjected(tau_proto::AgentUserMessageInjected {
                discovery_context: None,
                agent_id: agent_id.clone(),
                text: "inference input".to_owned(),
                inference_activation: true,
                message_class: Default::default(),
            }),
        )
        .expect("seed transcript head");
    store
        .append_agent_event_at(
            agent_id.as_str(),
            None,
            AgentEventParent::Under(tau_proto::NodeId::new(0)),
            Event::AgentInferenceDispatchStarted(tau_proto::AgentInferenceDispatchStarted {
                agent_id: agent_id.clone(),
                transaction_id: None,
                agent_prompt_id: tau_proto::AgentPromptId::parse("prompt-fold").expect("prompt id"),
                through: tau_proto::AgentHead::Node(tau_proto::NodeId::new(0)),
                model: "provider/model".into(),
                operation: tau_proto::PromptOperation::Inference,
                activation_cut: tau_proto::AgentHead::Root,
                output_length_continuation: None,
            }),
            UnixMicros::new(3),
        )
        .expect("marked inference checkpoint");
    drop(store);
    let persisted = AgentStore::open(root.path())
        .expect("reload durable store")
        .agent_events(agent_id.as_str())
        .expect("durable records");
    assert_eq!(
        persisted[0].fold_semantics,
        tau_core::AgentJournalFoldSemantics::CommitOrder
    );
    assert_eq!(
        persisted[2].fold_semantics,
        tau_core::AgentJournalFoldSemantics::InferenceDeferredInputV1
    );

    for format in [AgentTraceFormat::TauJsonl, AgentTraceFormat::OtlpJson] {
        let mut trace = prepare_agent_trace(
            root.path(),
            &agent_id,
            DescendantSelection::RootOnly,
            format,
        )
        .expect("prepare trace");
        let mut bytes = Vec::new();
        trace.copy_to(&mut bytes).expect("copy trace");
        let occurrences: Vec<serde_json::Value> = match format {
            AgentTraceFormat::TauJsonl => std::str::from_utf8(&bytes)
                .expect("UTF-8")
                .lines()
                .skip(1)
                .map(|line| serde_json::from_str(line).expect("native occurrence"))
                .collect(),
            AgentTraceFormat::OtlpJson => {
                let otlp: serde_json::Value = serde_json::from_slice(&bytes).expect("OTLP JSON");
                otlp["resourceSpans"][0]["scopeSpans"][0]["spans"][0]["events"]
                    .as_array()
                    .expect("agent span events")
                    .iter()
                    .map(|event| {
                        let raw = event["attributes"]
                            .as_array()
                            .expect("event attributes")
                            .iter()
                            .find(|attribute| attribute["key"] == "tau.event.raw")
                            .expect("raw occurrence");
                        serde_json::from_str(
                            raw["value"]["stringValue"].as_str().expect("raw JSON"),
                        )
                        .expect("OTLP occurrence")
                    })
                    .collect()
            }
            _ => unreachable!("only native and OTLP formats"),
        };
        assert_eq!(occurrences.len(), persisted.len());
        assert!(occurrences[0].get("fold_semantics").is_none());
        assert!(occurrences[1].get("fold_semantics").is_none());
        assert_eq!(
            occurrences[2]["fold_semantics"],
            "inference_deferred_input_v1"
        );
    }
}

/// Public store-backed JSONL and TOON exports must decode persisted
/// observation identities, preserve qualified timing, and keep incomplete
/// terminal captures in both modes, with whole-document JSONL/TOON parity
/// across resolved/incomplete calls, activation sources, and relationships.
#[test]
fn public_compact_exports_project_persisted_explicit_observations() {
    let (root, _native) = prepare_fixture();
    let agent_id = AgentId::parse("agent-stage").expect("agent id");
    let declaration = ObservationId::from_bytes([1; 16]);
    let dispatch = ObservationId::from_bytes([2; 16]);
    let classification = ObservationId::from_bytes([3; 16]);
    let terminal = ObservationId::from_bytes([4; 16]);
    let cancellation = ObservationId::from_bytes([5; 16]);
    let activation = ObservationId::from_bytes([6; 16]);
    let sent = ObservationId::from_bytes([7; 16]);
    let received = ObservationId::from_bytes([8; 16]);
    let semantic_text = format!("{}é-tail", "a".repeat(4_095));
    let retained_output = format!("{}diagnostic tail", "x".repeat(4_096));
    let call = ToolCallRef {
        declaration,
        item_index: 0,
    };
    let cancel_call = ToolCallRef {
        declaration,
        item_index: 3,
    };
    let mut store = AgentStore::open_fixture(root.path()).expect("store");
    let append = |store: &mut AgentStore, id, event, at| -> Result<(), tau_core::AgentStoreError> {
        store
            .append_agent_event_at_with_observation_id(
                agent_id.as_str(),
                None,
                AgentEventParent::InheritHead,
                event,
                UnixMicros::new(at),
                id,
            )
            .map(|_| ())
    };
    append(
        &mut store,
        declaration,
        Event::ProviderResponseFinished(tau_proto::ProviderResponseFinished {
            dispatch_to_first_semantic_us: None,
            compaction_input_bytes: None,
            error_category: None,
            automatic_compaction_decision: None,
            agent_prompt_id: "prompt-tools"
                .parse::<tau_proto::AgentPromptId>()
                .expect("known-safe AgentPromptId must be valid"),
            agent_id: agent_id.clone(),
            output_items: vec![
                ContextItem::ToolCall(tau_proto::ToolCallItem {
                    call_id: "call-shell".into(),
                    name: tau_proto::ToolName::new("shell_command"),
                    tool_type: tau_proto::ToolType::Function,
                    arguments: CborValue::Map(vec![(
                        CborValue::Text("command".into()),
                        CborValue::Text("printf done".into()),
                    )]),
                    raw_arguments_json: None,
                    responses_envelope: None,
                }),
                ContextItem::Message(tau_proto::MessageItem {
                    provider_content: Vec::new(),
                    role: tau_proto::ContextRole::Assistant,
                    content: vec![tau_proto::ContentPart::Text {
                        text: semantic_text.clone(),
                    }],
                    phase: Some(tau_proto::MessagePhase::FinalAnswer),
                    responses_raw_json: None,
                }),
                ContextItem::ReasoningText(tau_proto::ReasoningTextItem {
                    kind: tau_proto::ReasoningTextKind::Summary,
                    text: semantic_text.clone(),
                }),
                ContextItem::ToolCall(tau_proto::ToolCallItem {
                    call_id: "call-cancel".into(),
                    name: tau_proto::ToolName::new("cancel"),
                    tool_type: tau_proto::ToolType::Function,
                    arguments: CborValue::Map(Vec::new()),
                    raw_arguments_json: None,
                    responses_envelope: None,
                }),
            ],
            stop_reason: tau_proto::ProviderStopReason::ToolCalls,
            error: None,
            failure_kind: None,
            context_limit_telemetry: None,
            interrupted_retry: false,
            accepted_trailer_text: Vec::new(),
            full_tool_call_displays: Vec::new(),
            streamed_tool_items: Vec::new(),
            final_status_disposition: tau_proto::FinalStatusDisposition::Accepted,
            recovery_disposition: tau_proto::ContextRecoveryDisposition::None,
            output_length_disposition: tau_proto::OutputLengthDisposition::None,
            originator: tau_proto::PromptOriginator::User,
            usage: None,
            estimated_api_cost_increment: None,
            estimated_api_cost_rates: None,
            compaction_original_input_tokens: None,
            compaction_output_tokens: None,
            backend: None,
            provider_attempt: Default::default(),
            provider_response_id: None,
            ws_pool_delta: None,
        }),
        10,
    )
    .expect("declaration");
    append(
        &mut store,
        dispatch,
        Event::AgentToolDispatchObserved(tau_proto::AgentToolDispatchObserved { call }),
        12,
    )
    .expect("dispatch");
    append(
        &mut store,
        classification,
        Event::AgentToolTerminalClassified(tau_proto::AgentToolTerminalClassified {
            call,
            terminal,
            cause: tau_proto::ToolTerminalCause::Completed,
        }),
        19,
    )
    .expect("classification");
    append(
        &mut store,
        terminal,
        Event::ProviderToolResult(tau_proto::ToolResult {
            captured_output: Some(tau_proto::ToolFinalOutput {
                outcome: None,
                text: retained_output.clone(),
                omitted_bytes: 42,
            }),
            presentation: Default::default(),
            call_id: "call-shell".into(),
            tool_name: tau_proto::ToolName::new("shell_command"),
            tool_type: tau_proto::ToolType::Function,
            result: CborValue::Text("done".into()),
            provider_content: Vec::new(),
            kind: tau_proto::ToolResultKind::Final,
            display: None,
            originator: tau_proto::PromptOriginator::User,
        }),
        20,
    )
    .expect("terminal");
    append(
        &mut store,
        cancellation,
        Event::AgentToolCancellationRequested(tau_proto::AgentToolCancellationRequested {
            cancel_call,
            target_call: call,
        }),
        21,
    )
    .expect("cancellation relationship");
    append(
        &mut store,
        activation,
        Event::AgentActivationQueued(tau_proto::AgentActivationQueued {
            kind: tau_proto::ActivationKind::BackgroundCompletion,
            source_observation: Some(terminal),
            source_call: Some(call),
        }),
        22,
    )
    .expect("activation");
    append(
        &mut store,
        sent,
        Event::AgentMessageSent(tau_proto::AgentMessageSent {
            peer_address: None,
            review_recipient: None,
            message_id: tau_proto::AgentMessageId::parse("message-semantic")
                .expect("test identifier must satisfy its grammar"),
            sender_id: agent_id.clone(),
            recipient: tau_proto::AgentMessageRecipient::Agent {
                agent_id: AgentId::parse("agent-recipient").expect("agent"),
            },
            kind: tau_proto::AgentMessageKind::Message,
            sender_notice: None,
            message: semantic_text.clone().into(),
        }),
        23,
    )
    .expect("sent message");
    append(
        &mut store,
        received,
        Event::AgentMessageReceived(tau_proto::AgentMessageReceived {
            delivery_delay: None,
            peer_address: None,
            intended_recipient: None,
            route_request: None,
            peer_review: None,
            message_id: tau_proto::AgentMessageId::parse("message-semantic")
                .expect("test identifier must satisfy its grammar"),
            sender_id: AgentId::parse("agent-remote").expect("agent"),
            sender_session_id: None,
            cli_origin: None,
            recipient_id: agent_id.clone(),
            kind: tau_proto::AgentMessageKind::Message,
            watch_provider_status: None,
            watch_work_status: None,
            watch_long_wait: None,
            watch_lifecycle: None,
            sender_notice: None,
            recipient_notice: None,
            message: semantic_text.clone().into(),
        }),
        24,
    )
    .expect("received message");
    drop(store);

    let mut jsonl = prepare_agent_trace(
        root.path(),
        &agent_id,
        DescendantSelection::RootOnly,
        AgentTraceFormat::AgentToolsJsonl(AgentTraceMode::Lite),
    )
    .expect("JSONL");
    let mut json_bytes = Vec::new();
    jsonl.copy_to(&mut json_bytes).expect("copy JSONL");
    let json_values = std::str::from_utf8(&json_bytes)
        .expect("UTF-8")
        .lines()
        .map(|line| serde_json::from_str(line).expect("JSON record"))
        .collect::<Vec<serde_json::Value>>();
    let call_record = json_values
        .iter()
        .skip(1)
        .find(|record| record["record_type"] == "call")
        .expect("call record");
    assert_eq!(call_record["declaration_to_dispatch_us"], 2);
    assert_eq!(call_record["dispatch_to_terminal_us"], 8);
    assert_eq!(call_record["terminal"], terminal.to_string());
    assert_eq!(call_record["output"], "x".repeat(4_096));
    assert_eq!(call_record["output_complete"], false);
    let items = &json_values[1..];
    assert!(
        items
            .windows(2)
            .all(|pair| pair[0]["recorded_at_unix_micros"].as_u64()
                <= pair[1]["recorded_at_unix_micros"].as_u64())
    );
    for item in items {
        assert!(item["at_us"].is_u64());
        assert!(item["recorded_at_unix_micros"].is_u64());
        assert!(item["journal_seq"].is_u64());
        assert_eq!(item["agent_id"], "agent-stage");
    }
    for record_type in [
        "assistant_message",
        "assistant_reasoning",
        "message_sent",
        "message_received",
    ] {
        let item = items
            .iter()
            .find(|item| item["record_type"] == record_type)
            .expect("semantic item");
        assert_eq!(item["text"], "a".repeat(4_095));
        assert_eq!(item["text_bytes"], semantic_text.len());
        assert_eq!(item["text_lines"], 1);
        assert_eq!(item["text_complete"], false);
    }

    let mut toon = prepare_agent_trace(
        root.path(),
        &agent_id,
        DescendantSelection::RootOnly,
        AgentTraceFormat::AgentToolsToon(AgentTraceMode::Lite),
    )
    .expect("TOON");
    let mut toon_bytes = Vec::new();
    toon.copy_to(&mut toon_bytes).expect("copy TOON");
    let decoded: serde_json::Value =
        serde_toon::from_str(std::str::from_utf8(&toon_bytes).expect("UTF-8"))
            .expect("strict TOON");
    let mut expected = json_values[0].clone();
    expected["items"] = serde_json::Value::Array(json_values[1..].to_vec());
    assert_eq!(decoded, expected);

    let mut full = prepare_agent_trace(
        root.path(),
        &agent_id,
        DescendantSelection::RootOnly,
        AgentTraceFormat::AgentToolsJsonl(AgentTraceMode::Full),
    )
    .expect("full JSONL");
    let mut full_bytes = Vec::new();
    full.copy_to(&mut full_bytes).expect("copy full JSONL");
    let full_values = std::str::from_utf8(&full_bytes)
        .expect("UTF-8")
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).expect("JSON item"))
        .collect::<Vec<_>>();
    let (full_header, full_items) = full_values.split_first().expect("full header");
    let full_call = full_items
        .iter()
        .find(|item| item["call_id"] == "call-shell")
        .expect("full call");
    assert_eq!(full_call["terminal_resolution"], "resolved");
    assert_eq!(full_call["output"], retained_output);
    assert_eq!(full_call["output_complete"], false);
    assert!(full_call.get("output_bytes").is_none());
    assert!(full_call.get("output_lines").is_none());
    for record_type in [
        "assistant_message",
        "assistant_reasoning",
        "message_sent",
        "message_received",
    ] {
        let item = full_items
            .iter()
            .find(|item| item["record_type"] == record_type)
            .expect("full semantic item");
        assert_eq!(item["text"], semantic_text);
        assert_eq!(item["text_complete"], true);
    }

    let mut full_toon = prepare_agent_trace(
        root.path(),
        &agent_id,
        DescendantSelection::RootOnly,
        AgentTraceFormat::AgentToolsToon(AgentTraceMode::Full),
    )
    .expect("full TOON");
    let mut full_toon_bytes = Vec::new();
    full_toon
        .copy_to(&mut full_toon_bytes)
        .expect("copy full TOON");
    let decoded: serde_json::Value =
        serde_toon::from_str(std::str::from_utf8(&full_toon_bytes).expect("UTF-8"))
            .expect("strict TOON");
    let mut expected = full_header.clone();
    expected["items"] = serde_json::json!(full_items);
    assert_eq!(decoded, expected);
}

/// Sensitive staging uses a mode-0600 anonymous file whose procfs descriptor
/// has no live pathname that can survive process termination.
#[test]
#[cfg(target_os = "linux")]
fn prepared_trace_staging_is_private_and_anonymous() {
    let (_root, prepared) = prepare_fixture();
    assert_eq!(
        prepared.file.metadata().expect("metadata").mode() & 0o777,
        0o600
    );
    let descriptor = format!("/proc/self/fd/{}", prepared.file.as_raw_fd());
    let target = std::fs::read_link(descriptor).expect("descriptor target");
    let target = target.to_string_lossy();

    assert!(
        target.contains("(deleted)") || target.contains("/#"),
        "anonymous staging must have no live pathname: {target}"
    );
}

/// A destination write failure is returned without persisting or renaming the
/// anonymous staged artifact.
#[test]
fn prepared_trace_copy_propagates_destination_failure() {
    /// Destination that deterministically rejects every write.
    struct FailingWriter;
    impl std::io::Write for FailingWriter {
        fn write(&mut self, _buffer: &[u8]) -> std::io::Result<usize> {
            Err(path_std_io::Error::new(
                path_std_io::ErrorKind::BrokenPipe,
                "consumer exited",
            ))
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    let (_root, mut prepared) = prepare_fixture();
    let error = prepared
        .copy_to(&mut FailingWriter)
        .expect_err("copy must return destination failure");

    assert_eq!(error.kind(), std::io::ErrorKind::BrokenPipe);
}
