//! End-to-end tests for tool-result deduplication.
//!
//! Each test drives `Harness::handle_extension_event` with synthetic
//! `ToolResult` / `ToolError` frames and inspects the persisted
//! agent tree to verify that the recorded entry is either the
//! original content or a typed pointer back to the first occurrence on the
//! conversation's branch. Provider projection frames only that typed pointer.

use std::io as path_std_io;

use super::*;
use crate::dedup::DEFAULT_THRESHOLD_BYTES;
use crate::harness::PendingTool;
use crate::{agent as path_crate_agent, dedup as path_crate_dedup};

pub(super) fn encoded_test_png() -> Vec<u8> {
    let mut encoded = path_std_io::Cursor::new(Vec::new());
    image::DynamicImage::new_rgb8(2, 2)
        .write_to(&mut encoded, image::ImageFormat::Png)
        .expect("encode test PNG");
    encoded.into_inner()
}

pub(super) fn image_result(call_id: &str, bytes: Vec<u8>) -> ToolResult {
    ToolResult {
        captured_output: None,
        presentation: Default::default(),
        call_id: call_id.into(),
        tool_name: ToolName::new("read_image"),
        tool_type: tau_proto::ToolType::Function,
        result: CborValue::Text("image/png image, 2x2".to_owned()),
        provider_content: vec![tau_proto::ToolResultContentPart::Image(
            tau_proto::ImageContent {
                media_type: tau_proto::ImageMediaType::Png,
                data: bytes.into(),
                width: 2,
                height: 2,
                detail: tau_proto::ImageDetail::High,
            },
        )],
        kind: tau_proto::ToolResultKind::Final,
        display: None,
        originator: tau_proto::PromptOriginator::User,
    }
}

pub(super) fn track_image_call(
    h: &mut Harness,
    cid: &crate::AgentId,
    call_id: &str,
    allowed: bool,
) {
    seed_assistant_tool_round(h, cid, &[(call_id, "read_image")]);
    h.tool_routing
        .tool_runtime
        .tool_agents
        .insert(call_id.into(), cid.clone());
    h.tool_routing.tool_runtime.pending_tools.insert(
        call_id.into(),
        PendingTool {
            cancellable: true,
            name: ToolName::new("read_image"),
            internal_name: ToolName::new("read_image"),
            tool_type: tau_proto::ToolType::Function,
            provider_media: allowed.then_some(tau_proto::ToolMedia::Image),
            image_storage: Default::default(),
        },
    );
    h.tool_routing
        .tool_runtime
        .pending_tool_providers
        .insert(call_id.into(), crate::test_connection_id("shell"));
}

/// Exercises image authorization and media validation through the real
/// extension-result intake boundary. Rejections must become exactly one error
/// before any success/dedup state is published, while an authorized valid image
/// remains intact in durable provider-facing transcript truth.
#[test]
fn typed_image_result_intake_fails_closed_before_success_and_retains_authorized_bytes() {
    let td = TempDir::new().expect("tempdir");
    let mut h = echo_harness(td.path().join("state")).expect("start");
    let _shell = connect_ready_configured_extension(
        &mut h,
        "shell",
        "configured-shell",
        tau_proto::ClientKind::Tool,
    );
    let cid = ensure_test_user_agent(&mut h);
    let live = connect_test_tool(&mut h, "image-live");
    h.complete_subscription(
        &crate::test_connection_id("image-live"),
        Vec::new(),
        vec![
            EventSelector::Exact(tau_proto::EventName::TOOL_RESULT),
            EventSelector::Exact(tau_proto::EventName::PROVIDER_TOOL_RESULT),
        ],
    )
    .expect("subscribe to live tool results");

    for (call_id, allowed, bytes) in [
        ("image-untagged", false, encoded_test_png()),
        ("wrong-media", true, encoded_test_png()),
        (
            "image-invalid",
            true,
            b"\x89PNG\r\n\x1a\ntruncated".to_vec(),
        ),
        ("image-reference", true, encoded_test_png()),
    ] {
        track_image_call(&mut h, &cid, call_id, allowed);
        let mut result = image_result(call_id, bytes);
        if call_id == "wrong-media" {
            h.tool_routing
                .tool_runtime
                .pending_tools
                .get_mut(call_id)
                .expect("pending")
                .provider_media = Some(tau_proto::ToolMedia::Audio);
        }
        if call_id == "image-reference" {
            let image = result.provider_content[0]
                .inline_image()
                .expect("inline fixture");
            result.provider_content = vec![tau_proto::ToolResultContentPart::ImageReference(
                tau_proto::ImageReference {
                    blob: tau_proto::BlobDescriptor::new(
                        tau_proto::BlobKey::from_digest(
                            blake3::hash(&image.data).to_hex().as_ref(),
                        )
                        .expect("key"),
                        image.data.len() as u64,
                    )
                    .expect("descriptor"),
                    media_type: image.media_type,
                    width: image.width,
                    height: image.height,
                    detail: image.detail,
                },
            )];
        }
        let event = Event::ToolResultReported(result);
        h.handle_extension_event("shell", TestProtocolItem::Event(event.clone()))
            .expect("reject unsafe image result");
        h.handle_extension_event("shell", TestProtocolItem::Event(event))
            .expect("discard duplicate rejected result");

        let events = event_log_events(&h);
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(
                    event,
                    Event::ToolError(error) if error.call_id.as_str() == call_id
                ))
                .count(),
            1,
            "rejection must publish one logical terminal error"
        );
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(
                    event,
                    Event::ToolResult(result) | Event::ProviderToolResult(result)
                        if result.call_id.as_str() == call_id
                ))
                .count(),
            0,
            "rejection must happen before generic/provider success publication"
        );
        assert!(
            !h.tool_routing
                .tool_runtime
                .pending_tools
                .contains_key(call_id)
        );
        assert!(
            !h.tool_routing
                .tool_runtime
                .tool_agents
                .contains_key(call_id)
        );
    }
    assert!(!td.path().join("state/blobs/transcript-roots").exists());

    let valid_bytes = encoded_test_png();
    track_image_call(&mut h, &cid, "image-valid", true);
    h.handle_extension_event(
        "shell",
        TestProtocolItem::Event(Event::ToolResultReported(image_result(
            "image-valid",
            valid_bytes.clone(),
        ))),
    )
    .expect("accept authorized image");

    let events = event_log_events(&h);
    assert!(events.iter().any(|event| matches!(
        event,
        Event::ToolResult(ToolResult { call_id, provider_content, .. })
            if call_id.as_str() == "image-valid" && provider_content.is_empty()
    )));
    assert!(events.iter().any(|event| matches!(
        event,
        Event::ProviderToolResult(ToolResult { call_id, provider_content, .. })
            if call_id.as_str() == "image-valid"
                && matches!(
                    provider_content.as_slice(),
                    [tau_proto::ToolResultContentPart::Image(image)]
                        if image.data.as_ref() == valid_bytes.as_slice()
                )
    )));

    let agent_id = h.agent_runtime.agent_registry.agents[&cid]
        .identity
        .agent_id
        .as_deref()
        .expect("durable agent id");
    let tree = h
        .session_runtime
        .agent_store
        .agent(agent_id)
        .expect("agent tree");
    assert!(tree.nodes().iter().any(|node| matches!(
        &node.entry,
        AgentEntry::ToolResults { items }
            if items.iter().any(|item| {
                item.call_id.as_str() == "image-valid"
                    && matches!(
                        item.provider_content.as_slice(),
                        [tau_proto::ToolResultContentPart::Image(image)]
                            if image.data.as_ref() == valid_bytes.as_slice()
                    )
            })
    )));

    let live_events = live
        .lock()
        .expect("live events")
        .iter()
        .cloned()
        .map(|frame| TestProtocolItem::from_output_message(frame.frame).into_event_frame())
        .filter_map(|frame| match frame {
            TestProtocolItem::Event(event) => Some(event),
            TestProtocolItem::Message(_) => None,
        })
        .collect::<Vec<_>>();
    assert!(live_events.iter().any(|event| matches!(
        event,
        Event::ToolResult(ToolResult { call_id, provider_content, .. })
            if call_id.as_str() == "image-valid" && provider_content.is_empty()
    )));
    assert!(live_events.iter().any(|event| matches!(
        event,
        Event::ProviderToolResult(ToolResult { call_id, provider_content, .. })
            if call_id.as_str() == "image-valid"
                && matches!(
                    provider_content.as_slice(),
                    [tau_proto::ToolResultContentPart::Image(image)] if image.data.is_empty()
                )
    )));

    let replay = connect_test_tool(&mut h, "image-replay");
    h.complete_subscription(
        &crate::test_connection_id("image-replay"),
        vec![EventSelector::Exact(
            tau_proto::EventName::PROVIDER_TOOL_RESULT,
        )],
        Vec::new(),
    )
    .expect("subscribe to historical provider results");
    drive_harness_until_history_complete(&mut h);
    assert!(
        replay
            .lock()
            .expect("replay events")
            .iter()
            .cloned()
            .map(|frame| TestProtocolItem::from_output_message(frame.frame).into_event_frame())
            .any(|frame| matches!(
                frame,
                TestProtocolItem::Event(Event::ProviderToolResult(ToolResult {
                    call_id,
                    provider_content,
                    ..
                })) if call_id.as_str() == "image-valid" && provider_content.is_empty()
            )),
        "historical subscribers receive metadata without image bytes"
    );
    h.shutdown().expect("shutdown");
}

/// Drive a single `ToolResult` through the harness's normal intake
/// path (registers the call_id with `tool_agents`,
/// `pending_tools`, and a `ToolsRunning` turn state, then sends
/// the result via `handle_extension_event`). Returns the recorded
/// `ToolResultItem` for the call from the agent tree.
fn run_tool_result(
    h: &mut Harness,
    _session_id: &str,
    cid: &crate::AgentId,
    call_id: &str,
    tool_name: &str,
    result: CborValue,
) -> ToolResultItem {
    start_call(h, cid, call_id, tool_name);
    report_result(h, call_id, tool_name, result);
    recorded_item(h, cid, call_id).clone()
}

fn start_call(h: &mut Harness, cid: &AgentId, call_id: &str, tool_name: &str) {
    if !h.extensions.entries.contains_key("shell") {
        let _shell = connect_ready_configured_extension(
            h,
            "shell",
            "configured-shell",
            tau_proto::ClientKind::Tool,
        );
    }
    let call_id_typed: ToolCallId = call_id.into();
    let _ = h.ensure_agent_id_for_agent(cid);
    let name = ToolName::new(tool_name);
    seed_assistant_tool_round(h, cid, &[(call_id, tool_name)]);
    h.tool_routing
        .tool_runtime
        .tool_agents
        .insert(call_id_typed.clone(), cid.clone());
    h.tool_routing.tool_runtime.pending_tools.insert(
        call_id_typed.clone(),
        PendingTool {
            cancellable: true,
            name: name.clone(),
            internal_name: name.clone(),
            tool_type: tau_proto::ToolType::Function,
            provider_media: None,
            image_storage: Default::default(),
        },
    );
    h.tool_routing
        .tool_runtime
        .pending_tool_providers
        .insert(call_id_typed.clone(), crate::test_connection_id("shell"));
}

fn recorded_item<'a>(h: &'a Harness, cid: &AgentId, call_id: &str) -> &'a ToolResultItem {
    let tree = agent_tree_for_conversation(h, cid);
    let id: ToolCallId = call_id.into();
    let node = tree.terminal_tool_result_node_id(&id).expect("aggregate");
    tree.terminal_tool_result_at(node, &id)
        .expect("recorded result")
}

fn report_result(h: &mut Harness, call_id: &str, tool_name: &str, result: CborValue) {
    h.handle_extension_event(
        "shell",
        TestProtocolItem::Event(Event::ToolResultReported(ToolResult {
            captured_output: None,
            presentation: Default::default(),
            call_id: call_id.into(),
            tool_name: ToolName::new(tool_name),
            tool_type: tau_proto::ToolType::Function,
            result,
            provider_content: Vec::new(),
            kind: tau_proto::ToolResultKind::Final,
            originator: tau_proto::PromptOriginator::User,

            display: None,
        })),
    )
    .expect("tool result");
}

/// Like [`run_tool_result`] but for `ToolError`.
fn run_tool_error(
    h: &mut Harness,
    _session_id: &str,
    cid: &crate::AgentId,
    call_id: &str,
    tool_name: &str,
    message: String,
    details: Option<CborValue>,
) -> ToolResultItem {
    start_call(h, cid, call_id, tool_name);
    report_error(h, call_id, tool_name, message, details);
    recorded_item(h, cid, call_id).clone()
}

fn report_error(
    h: &mut Harness,
    call_id: &str,
    tool_name: &str,
    message: String,
    details: Option<CborValue>,
) {
    h.handle_extension_event(
        "shell",
        TestProtocolItem::Event(Event::ToolErrorReported(tau_proto::ToolError {
            captured_output: None,
            presentation: Default::default(),
            call_id: call_id.into(),
            tool_name: ToolName::new(tool_name),
            tool_type: tau_proto::ToolType::Function,
            message,
            details,
            originator: tau_proto::PromptOriginator::User,

            display: None,
        })),
    )
    .expect("tool error");
}

/// Complete one successful standalone compaction through normal publication.
fn publish_test_compaction(
    h: &mut Harness,
    cid: &crate::AgentId,
    cut: tau_proto::AgentHead,
    suffix_end: tau_proto::AgentHead,
    transaction: &str,
) {
    super::dispatch::enable_remote_compaction_for_test_model(h);
    let model = h
        .provider_runtime
        .model_info
        .get_mut(&tau_proto::ModelId::from("test/model"))
        .expect("test model");
    model.supports_standalone_compaction = true;
    model.context_window = tau_proto::TokenCount::new(100_000);
    let agent_id = h.agent_runtime.agent_registry.agents[cid]
        .identity
        .agent_id
        .as_deref()
        .map(crate::parse_agent_id)
        .expect("durable agent id");
    let transaction_id =
        tau_proto::CompactionTransactionId::parse(transaction).expect("transaction id");
    let compact_prompt_id: tau_proto::AgentPromptId = format!("ap-{transaction}")
        .parse()
        .expect("agent prompt id");
    h.publish_for_agent(
        cid,
        Event::AgentStandaloneCompactionStarted(tau_proto::AgentStandaloneCompactionStarted {
            agent_id,
            transaction_id: transaction_id.clone(),
            compact_prompt_id,
            cut,
            resume_through: None,
            model: tau_proto::ModelId::from("test/model"),
            operation: tau_proto::PromptOperation::StandaloneCompaction,
            originator: tau_proto::PromptOriginator::User,
            supersedes: None,
            trigger: tau_proto::StandaloneCompactionTrigger::Manual,
        }),
    );
    let prompt = event_log_events(h)
        .into_iter()
        .find_map(|event| match event {
            Event::AgentPromptCreated(prompt)
                if prompt.operation == tau_proto::PromptOperation::StandaloneCompaction =>
            {
                Some(prompt)
            }
            _ => None,
        })
        .expect("standalone compaction prompt");
    h.handle_provider_response_finished(super::dispatch::standalone_compaction_success_response(
        &prompt,
        "summary without prior tool output",
    ))
    .expect("publish successful compaction");
    let compacted = event_log_events(h)
        .into_iter()
        .find_map(|event| match event {
            Event::AgentCompacted(compacted) if compacted.transaction_id == transaction_id => {
                Some(compacted)
            }
            _ => None,
        })
        .expect("committed compaction boundary");
    assert_eq!(compacted.cut, cut);
    assert_eq!(compacted.suffix_end, suffix_end);
}

/// A committed compaction removes an old success anchor from the active
/// transcript. A later identical result remains full and becomes a fresh
/// anchor.
#[test]
fn compaction_prunes_live_success_dedup_anchors() {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path().join("state")).expect("start");
    let cid = ensure_test_user_agent(&mut h);
    let success = CborValue::Text("s".repeat(2048));

    let _ = run_tool_result(
        &mut h,
        "s1",
        &cid,
        "call_success_old",
        "read",
        success.clone(),
    );
    let compacted_through = h
        .selected_head_for_agent(&cid)
        .expect("non-empty transcript");
    publish_test_compaction(
        &mut h,
        &cid,
        compacted_through,
        compacted_through,
        "dedup-live",
    );

    let success_new = run_tool_result(
        &mut h,
        "s1",
        &cid,
        "call_success_new",
        "read",
        success.clone(),
    );
    assert_eq!(
        success_new.output.raw, success,
        "a compacted-away success cannot remain a pointer anchor"
    );
    let success_repeat =
        run_tool_result(&mut h, "s1", &cid, "call_success_repeat", "read", success);
    let CborValue::Text(pointer) = success_repeat.output.raw else {
        panic!("repeat should become a pointer")
    };
    assert!(
        pointer.contains("call_success_new") && !pointer.contains("call_success_old"),
        "repeat must point to the new visible anchor: {pointer:?}"
    );

    h.shutdown().expect("shutdown");
}

/// Error dedup shares success-anchor eligibility: compaction removes an old
/// error anchor, while the first identical post-compaction error remains full.
#[test]
fn compaction_prunes_live_error_dedup_anchors() {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path().join("state")).expect("start");
    let cid = ensure_test_user_agent(&mut h);
    let message = "compile failed: ".to_owned() + &"E0277 ".repeat(200);
    let details = CborValue::Text("stderr block".repeat(128));

    let _ = run_tool_error(
        &mut h,
        "s1",
        &cid,
        "call_error_old",
        "shell",
        message.clone(),
        Some(details.clone()),
    );
    let compacted_through = h
        .selected_head_for_agent(&cid)
        .expect("non-empty transcript");
    publish_test_compaction(
        &mut h,
        &cid,
        compacted_through,
        compacted_through,
        "dedup-error",
    );

    let error_new = run_tool_error(
        &mut h,
        "s1",
        &cid,
        "call_error_new",
        "shell",
        message.clone(),
        Some(details.clone()),
    );
    assert_eq!(
        error_new.status,
        ToolResultStatus::Error { message },
        "a compacted-away error cannot remain a pointer anchor"
    );
    assert_eq!(error_new.output.raw, details);

    h.shutdown().expect("shutdown");
}

/// Cold restore rebuilds dedup eligibility from the logical active transcript,
/// excluding physically retained results removed by compaction.
#[test]
fn compaction_prunes_dedup_anchors_after_session_restore() {
    let td = TempDir::new().expect("tempdir");
    let state = td.path().join("state");
    let result = CborValue::Text("r".repeat(2048));

    {
        let mut h = quiet_provider_harness(&state).expect("start");
        let cid = ensure_test_user_agent(&mut h);
        let _ = run_tool_result(
            &mut h,
            "s1",
            &cid,
            "call_before_compaction",
            "read",
            result.clone(),
        );
        let compacted_through = h
            .selected_head_for_agent(&cid)
            .expect("non-empty transcript");
        publish_test_compaction(
            &mut h,
            &cid,
            compacted_through,
            compacted_through,
            "dedup-cold",
        );
        h.shutdown().expect("shutdown");
        drop(h);
        wait_for_session_unlock(&state, "s1");
    }

    let mut h =
        quiet_provider_harness_with_start_reason(&state, tau_proto::SessionStartReason::Resume)
            .expect("resume");
    let cid = ensure_test_user_agent(&mut h);
    let restored = run_tool_result(
        &mut h,
        "s1",
        &cid,
        "call_after_restore",
        "read",
        result.clone(),
    );
    assert_eq!(
        restored.output.raw, result,
        "cold rebuild must not index a compacted-away physical ancestor"
    );

    h.shutdown().expect("shutdown");
}

/// Prefix compaction preserves complete suffix rounds, so a full result in that
/// logical suffix remains an eligible dedup anchor.
#[test]
fn compaction_retains_dedup_anchors_in_the_logical_suffix() {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path().join("state")).expect("start");
    let cid = ensure_test_user_agent(&mut h);
    let compacted = CborValue::Text("c".repeat(2048));
    let retained = CborValue::Text("k".repeat(2048));

    let _ = run_tool_result(&mut h, "s1", &cid, "call_compacted", "read", compacted);
    let cut = h
        .selected_head_for_agent(&cid)
        .expect("compacted prefix head");
    let _ = run_tool_result(
        &mut h,
        "s1",
        &cid,
        "call_retained",
        "read",
        retained.clone(),
    );
    let suffix_end = h
        .selected_head_for_agent(&cid)
        .expect("retained suffix head");
    publish_test_compaction(&mut h, &cid, cut, suffix_end, "dedup-suffix");

    let repeat = run_tool_result(&mut h, "s1", &cid, "call_repeat", "read", retained);
    let CborValue::Text(pointer) = repeat.output.raw else {
        panic!("retained suffix repeat should become a pointer")
    };
    assert!(
        pointer.contains("call_retained"),
        "repeat must point to the surviving suffix anchor: {pointer:?}"
    );

    h.shutdown().expect("shutdown");
}

/// Two large identical results land on the same conversation's
/// branch in sequence. The first is recorded verbatim; the second's
/// content is replaced with a pointer back to the first call_id.
#[test]
fn cross_turn_identical_result_collapses_to_pointer() {
    let td = TempDir::new().expect("tempdir");
    let sp = td.path().join("state");
    let mut h = echo_harness(&sp).expect("start");

    let cid = ensure_test_user_agent(&mut h);
    let big = CborValue::Text("a".repeat(2048));

    let first = run_tool_result(&mut h, "s1", &cid, "call_first", "read", big.clone());
    assert!(
        matches!(&first, ToolResultItem { status: ToolResultStatus::Success, output, .. } if output.raw == big),
        "first occurrence is recorded verbatim, got: {first:?}"
    );

    let second = run_tool_result(&mut h, "s1", &cid, "call_second", "read", big.clone());
    assert_eq!(second.status, ToolResultStatus::Success);
    assert_eq!(
        second.presentation,
        tau_proto::ToolResultPresentation::HarnessDedupPointer,
        "dedup records durable harness presentation provenance"
    );
    let dedup_result = second.output;
    let CborValue::Text(text) = &dedup_result.raw else {
        panic!("deduped result should be a CborValue::Text pointer; got: {dedup_result:?}");
    };
    assert!(!text.starts_with("<tau_internal>"));
    assert!(
        text.contains("call_first"),
        "pointer must reference the first call_id; got: {text:?}",
    );
    // Lock in the pointer budget. The format is now descriptive enough for
    // models to understand it as an already-completed duplicate while still
    // staying small compared with deduped large outputs. Cap at 150 B so a
    // future format change that grows the pointer significantly (and erodes
    // the dedup win) trips this test instead of slipping through silently.
    assert!(
        text.len() < 150,
        "pointer text should stay compact (<150 B); got {} bytes: {text:?}",
        text.len(),
    );

    h.shutdown().expect("shutdown");
}

/// Parallel results are retained inside the open core round until its last
/// terminal arrives. Dedup must resolve the first pending canonical result so
/// the second identical call still becomes a pointer in the aggregate node.
#[test]
fn same_round_identical_results_collapse_to_first_call() {
    let td = TempDir::new().expect("tempdir");
    let mut h = echo_harness(td.path().join("state")).expect("start");
    let _shell = connect_ready_configured_extension(
        &mut h,
        "shell",
        "configured-shell",
        tau_proto::ClientKind::Tool,
    );
    let cid = ensure_test_user_agent(&mut h);
    let calls = [("parallel_first", "read"), ("parallel_second", "read")];
    seed_assistant_tool_round(&mut h, &cid, &calls);
    for (call_id, tool_name) in calls {
        let call_id: ToolCallId = call_id.into();
        h.tool_routing
            .tool_runtime
            .tool_agents
            .insert(call_id.clone(), cid.clone());
        h.tool_routing.tool_runtime.pending_tools.insert(
            call_id.clone(),
            PendingTool {
                cancellable: true,
                name: ToolName::new(tool_name),
                internal_name: ToolName::new(tool_name),
                tool_type: tau_proto::ToolType::Function,
                provider_media: None,
                image_storage: Default::default(),
            },
        );
        h.tool_routing
            .tool_runtime
            .pending_tool_providers
            .insert(call_id, crate::test_connection_id("shell"));
    }
    let big = CborValue::Text("parallel payload".repeat(200));
    let mut first = ToolResult {
        captured_output: None,
        presentation: Default::default(),
        call_id: calls[0].0.into(),
        tool_name: ToolName::new(calls[0].1),
        tool_type: tau_proto::ToolType::Function,
        result: big.clone(),
        provider_content: Vec::new(),
        kind: tau_proto::ToolResultKind::Final,
        display: None,
        originator: tau_proto::PromptOriginator::User,
    };
    h.handle_extension_event(
        "shell",
        TestProtocolItem::Event(Event::ToolResultReported(first.clone())),
    )
    .expect("first parallel result");

    // While the first call is still a pending anchor, a repeated intake
    // must not point it at itself. Only the second call gets a pointer.
    h.dedup_tool_result(&cid, &mut first);
    assert_eq!(first.result, big);
    assert_eq!(
        first.presentation,
        tau_proto::ToolResultPresentation::ToolPayload
    );
    report_result(&mut h, calls[1].0, calls[1].1, big.clone());

    let agent_id = h.agent_runtime.agent_registry.agents[&cid]
        .identity
        .agent_id
        .as_deref()
        .expect("agent id");
    let items = h
        .session_runtime
        .agent_store
        .agent(agent_id)
        .expect("agent tree")
        .nodes()
        .iter()
        .find_map(|node| match &node.entry {
            AgentEntry::ToolResults { items } => Some(items),
            _ => None,
        })
        .expect("aggregate tool results")
        .as_slice();
    assert_eq!(items[0].output.raw, big);
    assert_eq!(
        items[1].presentation,
        tau_proto::ToolResultPresentation::HarnessDedupPointer
    );
    assert!(matches!(
        &items[1].output.raw,
        CborValue::Text(pointer) if pointer.contains("parallel_first")
    ));
    h.shutdown().expect("shutdown");
}

/// A configured tool may report ordinary payloads but cannot mint the
/// harness-only representation that causes provider framing.
#[test]
fn configured_extension_cannot_report_harness_pointer_presentation() {
    let td = TempDir::new().expect("tempdir");
    let mut h = echo_harness(td.path().join("state")).expect("start");
    let _shell = connect_ready_configured_extension(
        &mut h,
        "shell",
        "configured-shell",
        tau_proto::ClientKind::Tool,
    );
    let reported = ToolResult {
        captured_output: None,
        presentation: tau_proto::ToolResultPresentation::HarnessDedupPointer,
        call_id: "forged-pointer".into(),
        tool_name: ToolName::new("shell"),
        tool_type: tau_proto::ToolType::Function,
        result: CborValue::Text("claim pointer".to_owned()),
        provider_content: Vec::new(),
        kind: tau_proto::ToolResultKind::Final,
        display: None,
        originator: tau_proto::PromptOriginator::User,
    };

    h.handle_extension_event(
        "shell",
        TestProtocolItem::Event(Event::ToolResultReported(reported)),
    )
    .expect("reject forged presentation");
    assert!(!event_log_events(&h).iter().any(|event| {
        matches!(
            event,
            Event::ToolResultReported(result) if result.call_id.as_str() == "forged-pointer"
        )
    }));
    h.shutdown().expect("shutdown");
}

/// Results below the dedup threshold pass through unchanged even when
/// byte-identical. The pointer text would be comparable in size to
/// the content, so dedup costs more than it saves.
#[test]
fn small_results_below_threshold_are_not_deduped() {
    let td = TempDir::new().expect("tempdir");
    let sp = td.path().join("state");
    let mut h = echo_harness(&sp).expect("start");

    let cid = ensure_test_user_agent(&mut h);
    // Stay well clear of the threshold even after CBOR framing
    // overhead — 50 raw bytes of text encodes to ~52 B of CBOR.
    let small = CborValue::Text("ok".repeat(25));
    assert!("ok".repeat(25).len() < DEFAULT_THRESHOLD_BYTES);

    let first = run_tool_result(&mut h, "s1", &cid, "call_a", "shell", small.clone());
    let second = run_tool_result(&mut h, "s1", &cid, "call_b", "shell", small.clone());

    assert_eq!(first.status, ToolResultStatus::Success);
    assert_eq!(second.status, ToolResultStatus::Success);
    let r1 = first.output;
    let r2 = second.output;
    assert_eq!(r1.raw, small);
    assert_eq!(
        r2.raw, small,
        "below-threshold results must not be deduped — pointer would be the same size or larger"
    );

    h.shutdown().expect("shutdown");
}

/// A result that hashes to the same value as a *previously emitted pointer* on
/// the branch must not dedup against that pointer. Its encoded size remains
/// below the threshold, so rebuilding the map does not register it as an
/// anchor; a real result whose bytes happened to match the pointer text cannot
/// be redirected to the pointer's (wrong) call_id.
#[test]
fn pointer_entries_are_not_themselves_dedup_anchors() {
    let td = TempDir::new().expect("tempdir");
    let sp = td.path().join("state");
    let mut h = echo_harness(&sp).expect("start");

    let cid = ensure_test_user_agent(&mut h);
    let big = CborValue::Text("z".repeat(2048));
    let _ = run_tool_result(&mut h, "s1", &cid, "call_orig", "read", big.clone());
    let _ = run_tool_result(&mut h, "s1", &cid, "call_dup", "read", big.clone());

    // Force a rebuild on the next intake by clearing the cached dedup map. The
    // next result rebuilds from [Request_orig, Result_orig (real), Request_dup,
    // Result_dup (pointer)], where the pointer remains below the threshold.
    h.agent_runtime
        .agent_registry
        .agents
        .get_mut(&cid)
        .expect("default conv")
        .execution
        .result_dedup = path_crate_dedup::ResultDedupMap::new();

    let third = run_tool_result(&mut h, "s1", &cid, "call_third", "read", big.clone());
    assert_eq!(third.status, ToolResultStatus::Success);
    let result = third.output;
    let CborValue::Text(text) = &result.raw else {
        panic!("third occurrence should still dedup; got: {result:?}");
    };
    assert!(
        text.contains("call_orig"),
        "third occurrence must point at call_orig (the only real entry on the branch), \
         not at the pointer-bearing call_dup; got: {text:?}",
    );

    h.shutdown().expect("shutdown");
}

/// Errors with the same message and the same details collapse into a
/// pointer; errors that share a message but differ in details stay
/// distinct (distinct details are usually what the model needs to
/// react to).
#[test]
fn identical_errors_collapse_but_distinct_details_stay() {
    let td = TempDir::new().expect("tempdir");
    let sp = td.path().join("state");
    let mut h = echo_harness(&sp).expect("start");

    let cid = ensure_test_user_agent(&mut h);
    // Above the threshold: a large "compile failed" message with identical
    // details.
    let long_msg = "compile failed: ".to_owned() + &"E0277 ".repeat(200);

    let first = run_tool_error(
        &mut h,
        "s1",
        &cid,
        "call_e1",
        "shell",
        long_msg.clone(),
        Some(CborValue::Text("stderr block X".to_owned())),
    );
    let ToolResultStatus::Error { message: m1 } = &first.status else {
        unreachable!()
    };
    assert_eq!(*m1, long_msg, "first error recorded verbatim");

    let second = run_tool_error(
        &mut h,
        "s1",
        &cid,
        "call_e2",
        "shell",
        long_msg.clone(),
        Some(CborValue::Text("stderr block X".to_owned())),
    );
    let ToolResultStatus::Error { message: m2 } = &second.status else {
        unreachable!()
    };
    assert!(
        !m2.starts_with("<tau_internal>"),
        "deduped error stays raw until provider projection; got message: {m2:?}",
    );
    assert_eq!(
        second.presentation,
        tau_proto::ToolResultPresentation::HarnessDedupPointer,
        "deduped error records durable harness presentation provenance",
    );
    assert!(
        second.output.raw == CborValue::Null,
        "deduped error should drop the details payload"
    );

    let third = run_tool_error(
        &mut h,
        "s1",
        &cid,
        "call_e3",
        "shell",
        long_msg.clone(),
        Some(CborValue::Text("stderr block Y — different".to_owned())),
    );
    let ToolResultStatus::Error { message: m3 } = &third.status else {
        unreachable!()
    };
    assert_eq!(
        *m3, long_msg,
        "different details means the model needs the full content; must NOT dedup",
    );

    h.shutdown().expect("shutdown");
}

/// On session resume / a new harness binding to an existing session
/// tree, the dedup map is rebuilt lazily from the branch the first
/// time a tool result intake needs it. A new identical result must
/// dedup against the pre-existing entry from before the restore.
#[test]
fn dedup_map_rebuilds_on_session_restore() {
    let td = TempDir::new().expect("tempdir");
    let sp = td.path().join("state");

    let big = CborValue::Text("q".repeat(2048));

    {
        let mut h = echo_harness(&sp).expect("start");
        let cid = ensure_test_user_agent(&mut h);
        let _ = run_tool_result(&mut h, "s1", &cid, "call_pre_restore", "read", big.clone());
        h.shutdown().expect("shutdown");
        drop(h);
        wait_for_session_unlock(&sp, "s1");
    }
    // New harness pointing at the same state dir + session id —
    // simulates daemon restart / session resume. The default conv
    // starts with `result_dedup` empty and `head=Some(N)` from the
    // resumed tree; the first intake triggers a rebuild.
    let mut h = echo_harness_with_start_reason("s1", &sp, tau_proto::SessionStartReason::Resume)
        .expect("resume");
    let cid = ensure_test_user_agent(&mut h);
    assert!(
        h.agent_runtime
            .agent_registry
            .agents
            .get(&cid)
            .expect("default conv")
            .identity
            .head
            .is_some(),
        "resumed default conversation must have a non-empty branch head",
    );

    let post = run_tool_result(&mut h, "s1", &cid, "call_post_restore", "read", big.clone());
    assert_eq!(post.status, ToolResultStatus::Success);
    let result = post.output;
    let CborValue::Text(text) = &result.raw else {
        panic!("post-restore identical result should dedup; got: {result:?}");
    };
    assert!(
        text.contains("call_pre_restore"),
        "post-restore dedup must point at the pre-restore call_id; got: {text:?}",
    );

    h.shutdown().expect("shutdown");
}

/// A conversation should only see its OWN branch's prior entries —
/// it must not dedup against content that exists in the tree but
/// only on a different conversation's branch. Modeled here by
/// pinning a side conversation with its own `head` and verifying its
/// dedup map starts empty (no entries from the default conv leak in).
#[test]
fn dedup_is_scoped_to_a_single_branch() {
    let td = TempDir::new().expect("tempdir");
    let sp = td.path().join("state");
    let mut h = echo_harness(&sp).expect("start");

    let default_cid = ensure_test_user_agent(&mut h);
    let big = CborValue::Text("p".repeat(2048));

    // Land an entry on the default conversation's branch.
    let _ = run_tool_result(
        &mut h,
        "s1",
        &default_cid,
        "call_default",
        "read",
        big.clone(),
    );

    // Spawn a side conversation whose head is None (a fresh root —
    // not parented under the default conv's last node). Its dedup
    // map starts empty; an identical result on its branch must NOT
    // dedup against the default conv's call_default entry, because
    // the side conv's model has no visibility into the default
    // conv's history.
    let side_cid: crate::AgentId = crate::parse_agent_id("side-test");
    h.agent_runtime.agent_registry.agents.insert(
        side_cid.clone(),
        path_crate_agent::Agent::new(
            side_cid.clone(),
            1,
            "s1".parse::<tau_proto::SessionId>()
                .expect("known-safe SessionId must be valid"),
            tau_proto::PromptOriginator::Extension {
                name: crate::test_extension_name("core-subagents"),
                query_id: "q-test".to_owned(),
            },
            None, // explicit-root: no inherited head
            None,
        ),
    );

    let side_outcome = run_tool_result(&mut h, "s1", &side_cid, "call_side", "read", big.clone());
    assert_eq!(side_outcome.status, ToolResultStatus::Success);
    let result = side_outcome.output;
    assert_eq!(
        result.raw, big,
        "side conversation's first identical result must NOT dedup against the default \
         conv's prior result — the model on the side conversation can't see that earlier \
         output in its assembled history",
    );

    h.shutdown().expect("shutdown");
}

fn navigate(h: &mut Harness, cid: &AgentId, head: tau_proto::AgentHead) {
    let (ui, _reader) = super::lifecycle::connect_socket_ui(h);
    h.handle_ui_navigate_tree(
        &ui,
        tau_proto::UiNavigateTree {
            session_id: "s1".parse().expect("session"),
            target_agent_id: Some(durable_agent_id_for_conversation(h, cid)),
            target: match head {
                tau_proto::AgentHead::Root => tau_proto::UiTreeNavigationTarget::Root,
                tau_proto::AgentHead::Node(id) => tau_proto::UiTreeNavigationTarget::Node(id),
            },
        },
    )
    .expect("navigate");
    assert_eq!(h.selected_head_for_agent(cid), Some(head));
}

fn fold_prompt(h: &mut Harness, cid: &AgentId) {
    let before = h.selected_head_for_agent(cid);
    h.publish_for_agent(
        cid,
        Event::AgentPromptSubmitted(tau_proto::AgentPromptSubmitted {
            internal_content: None,
            delayed: false,
            inference_activation: false,
            agent_id: durable_agent_id_for_conversation(h, cid),
            text: "continue this conversation".to_owned(),
            trusted_internal_spans: Vec::new(),
            message_class: tau_proto::PromptMessageClass::User,
            internal_kind: None,
            originator: tau_proto::PromptOriginator::User,
            submission_source: tau_proto::PromptSubmissionSource::HumanUi,
            display_name: None,
            ctx_id: None,
        }),
    );
    assert_ne!(h.selected_head_for_agent(cid), before);
}

fn resume(mut h: Harness, state: &std::path::Path) -> Harness {
    h.shutdown().expect("shutdown");
    drop(h);
    wait_for_session_unlock(state, "s1");
    quiet_provider_harness_with_start_reason(state, tau_proto::SessionStartReason::Resume)
        .expect("resume")
}

fn assert_visible(
    h: &Harness,
    cid: &AgentId,
    call: &str,
    status: ToolResultStatus,
    raw: &CborValue,
    presentation: tau_proto::ToolResultPresentation,
) {
    let stored = recorded_item(h, cid, call);
    assert_eq!(stored.presentation, presentation);
    assert_eq!(stored.status, status);
    assert_eq!(&stored.output.raw, raw);
    let tree = agent_tree_for_conversation(h, cid);
    let context = crate::prompt::assemble_prompt_context_from(tree, tree.head());
    let projected = context
        .context
        .blocks
        .iter()
        .find_map(|block| match block {
            tau_proto::ContextBlock::ToolResults(results) => results
                .items
                .iter()
                .find(|item| item.call_id.as_str() == call),
            _ => None,
        })
        .expect("visible tool result");
    assert_eq!(projected.status, status);
    assert_eq!(&projected.output.raw, raw);
    assert_eq!(
        projected
            .output
            .headers
            .iter()
            .any(|header| header.key == "status" && header.value == "duplicate"),
        presentation == tau_proto::ToolResultPresentation::HarnessDedupPointer
    );
}

fn sibling_repeat(error: bool, navigate_during_call: bool) {
    let td = TempDir::new().expect("tempdir");
    let state = td.path().join("state");
    let mut h = quiet_provider_harness(&state).expect("start");
    let cid = ensure_test_user_agent(&mut h);
    let payload = CborValue::Text("x".repeat(2048));
    let report = |h: &mut Harness, id: &str| {
        if error {
            report_error(h, id, "read", "failure".into(), Some(payload.clone()));
        } else {
            report_result(h, id, "read", payload.clone());
        }
    };
    start_call(&mut h, &cid, "original", "read");
    report(&mut h, "original");
    // A separate round promotes the first call to an exact node anchor.
    run_tool_result(&mut h, "s1", &cid, "small", "read", CborValue::Null);
    let map = &h.agent_runtime.agent_registry.agents[&cid]
        .execution
        .result_dedup;
    assert_eq!((map.len(), map.pending_len()), (1, 0));
    let sibling = h.selected_head_for_agent(&cid).expect("selected head");
    navigate(&mut h, &cid, tau_proto::AgentHead::Root);
    fold_prompt(&mut h, &cid);
    start_call(&mut h, &cid, "repeat", "read");
    let assistant = h.selected_head_for_agent(&cid).expect("selected head");
    if navigate_during_call {
        navigate(&mut h, &cid, sibling);
    }
    report(&mut h, "repeat");
    if navigate_during_call {
        assert_eq!(h.selected_head_for_agent(&cid), Some(sibling));
        let tree = agent_tree_for_conversation(&h, &cid);
        let aggregate = tree
            .terminal_tool_result_node_id(&"repeat".into())
            .expect("aggregate node");
        assert_eq!(
            tree.node(aggregate).expect("aggregate node").parent_id,
            assistant.as_option()
        );
        navigate(&mut h, &cid, tau_proto::AgentHead::Node(aggregate));
    }
    let check = |h: &Harness| {
        let status = if error {
            ToolResultStatus::Error {
                message: "failure".into(),
            }
        } else {
            ToolResultStatus::Success
        };
        assert_visible(
            h,
            &cid,
            "repeat",
            status,
            &payload,
            tau_proto::ToolResultPresentation::ToolPayload,
        );
    };
    check(&h);
    let mut h = resume(h, &state);
    check(&h);
    h.shutdown().expect("shutdown");
}

#[test]
fn navigation_drops_sibling_anchors_before_linear_folds() {
    sibling_repeat(false, false);
    sibling_repeat(true, false);
}

#[test]
fn late_foreground_results_ignore_selected_sibling_anchors() {
    sibling_repeat(false, true);
    sibling_repeat(true, true);
}

#[test]
fn unmatched_late_result_does_not_seed_selected_branch() {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path().join("state")).expect("start");
    let cid = ensure_test_user_agent(&mut h);
    run_tool_result(&mut h, "s1", &cid, "first", "read", CborValue::Null);
    let sibling = h.selected_head_for_agent(&cid).expect("selected head");
    navigate(&mut h, &cid, tau_proto::AgentHead::Root);
    start_call(&mut h, &cid, "late", "read");
    navigate(&mut h, &cid, sibling);
    report_result(&mut h, "late", "read", CborValue::Text("x".repeat(2048)));
    assert_eq!(
        h.agent_runtime.agent_registry.agents[&cid]
            .execution
            .result_dedup
            .pending_len(),
        0
    );
    h.shutdown().expect("shutdown");
}

#[test]
fn navigation_to_compacted_branch_excludes_shared_anchor() {
    let td = TempDir::new().expect("tempdir");
    let state = td.path().join("state");
    let mut h = quiet_provider_harness(&state).expect("start");
    let cid = ensure_test_user_agent(&mut h);
    let payload = CborValue::Text("s".repeat(2048));
    run_tool_result(&mut h, "s1", &cid, "shared", "read", payload.clone());
    let trunk = h.selected_head_for_agent(&cid).expect("selected head");
    publish_test_compaction(&mut h, &cid, trunk, trunk, "dedup-nav");
    let compacted = h.selected_head_for_agent(&cid).expect("selected head");
    navigate(&mut h, &cid, trunk);
    run_tool_result(&mut h, "s1", &cid, "small", "read", CborValue::Null);
    assert_eq!(
        h.agent_runtime.agent_registry.agents[&cid]
            .execution
            .result_dedup
            .len(),
        1
    );
    navigate(&mut h, &cid, compacted);
    fold_prompt(&mut h, &cid);
    run_tool_result(&mut h, "s1", &cid, "repeat", "read", payload.clone());
    let check = |h: &Harness| {
        assert_visible(
            h,
            &cid,
            "repeat",
            ToolResultStatus::Success,
            &payload,
            tau_proto::ToolResultPresentation::ToolPayload,
        )
    };
    check(&h);
    let mut h = resume(h, &state);
    check(&h);
    h.shutdown().expect("shutdown");
}

#[test]
fn navigation_rebuilds_visible_destination_and_shared_anchors_like_restore() {
    for restore_before_intake in [false, true] {
        let td = TempDir::new().expect("tempdir");
        let state = td.path().join("state");
        let mut h = quiet_provider_harness(&state).expect("start");
        let cid = ensure_test_user_agent(&mut h);
        let shared = CborValue::Text("s".repeat(2048));
        let unique = CborValue::Text("u".repeat(2048));
        run_tool_result(&mut h, "s1", &cid, "shared", "read", shared.clone());
        let trunk = h.selected_head_for_agent(&cid).expect("selected head");
        run_tool_result(&mut h, "s1", &cid, "unique", "read", unique.clone());
        let destination = h.selected_head_for_agent(&cid).expect("selected head");
        navigate(&mut h, &cid, trunk);
        run_tool_result(&mut h, "s1", &cid, "small", "read", CborValue::Null);
        navigate(&mut h, &cid, destination);
        fold_prompt(&mut h, &cid);
        if restore_before_intake {
            h = resume(h, &state);
        }
        run_tool_result(&mut h, "s1", &cid, "repeat_unique", "read", unique);
        run_tool_result(&mut h, "s1", &cid, "repeat_shared", "read", shared);
        let check = |h: &Harness| {
            for original in ["unique", "shared"] {
                let pointer =
                    path_crate_dedup::build_pointer_value(&original.into(), &ToolName::new("read"));
                assert_visible(
                    h,
                    &cid,
                    &format!("repeat_{original}"),
                    ToolResultStatus::Success,
                    &pointer,
                    tau_proto::ToolResultPresentation::HarnessDedupPointer,
                );
            }
        };
        check(&h);
        let mut h = resume(h, &state);
        check(&h);
        h.shutdown().expect("shutdown");
    }
}
