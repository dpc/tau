//! Real worker callbacks through the configured utility report boundary.
use tau_proto::{InputModality, ToolResultContentPart};

use super::*;
use crate::blob_store::{BlobStore, put_fixture};
use crate::harness::tests::dedup;

fn fixture(dir: &std::path::Path, durable: bool, capable: bool) -> (Harness, AgentPromptCreated) {
    if durable {
        // Keep startup retention out of the blob verification cuts.
        crate::retention_cleanup::finish_next_cleanup_during_startup();
    }
    let mut h = quiet_provider_harness_with_start_reason_and_storage_mode(
        dir,
        tau_proto::SessionStartReason::Initial,
        if durable {
            crate::HarnessStorageMode::Durable
        } else {
            crate::HarnessStorageMode::MemoryOnly
        },
    )
    .expect("fixture");
    enable_worker(&mut h, Codemode::ExecOnly);
    connect_ready_configured_extension(&mut h, "reader", "reader", tau_proto::ClientKind::Tool);
    for model in h.provider_runtime.model_info.values_mut() {
        model.input_modalities.push(InputModality::Image);
        model.tool_result_modalities.push(InputModality::Image);
        if capable {
            model.supported_tool_types.push(tau_proto::ToolType::Custom);
            model
                .tags
                .push(tau_proto::ModelTag::new(tau_proto::BACKGROUND_IMAGES_TAG));
        }
    }
    let mut spec = shared_test_tool_spec("read_image");
    spec.model_visible_name = Some(ToolName::new("view_image"));
    spec.tags = ["blob:read:image", "provider-content:image"]
        .map(tau_proto::ToolTag::new)
        .to_vec();
    spec.background_support = Some(tau_proto::BackgroundSupport::Never);
    spec.parameters = Some(
        serde_json::json!({"type":"object","properties":{"key":{"type":"string"},"mode":{"type":"string"},"region":{"type":"object"}},"required":["key"]}),
    );
    h.tool_routing
        .registry
        .register(&crate::test_connection_id("reader"), spec);
    let prompt = start_exec_prompt(&mut h, true);
    if durable {
        // The private read_image dispatch freezes its storage mode. Wait
        // for the journal worker to prepare the agent's lease before it
        // can choose Inline while the fixture expects Blob.
        let owner = h.session_runtime.persistence_owner.as_ref().expect("owner");
        assert_eq!(
            owner.wait_for_latest_durability_for_test(Duration::from_secs(3)),
            tau_core::DurabilityBarrierOutcome::Durable,
        );
    }
    assert!(!prompt.tools.iter().any(|s| s.name.as_str() == "read_image"));
    assert_eq!(prompt.system_prompt.contains("print_image("), capable);
    (h, prompt)
}

fn report(h: &mut Harness, durable: bool) {
    let call = nested_calls(h, "outer", "read_image")
        .pop()
        .expect("private call");
    assert_eq!(
        h.tool_routing.tool_runtime.pending_tools[&call].image_storage,
        if durable {
            tau_proto::PreparedImageStorage::Blob
        } else {
            tau_proto::PreparedImageStorage::Inline
        },
        "prepared-image storage must agree with the producer fixture",
    );
    let bytes = dedup::encoded_test_png();
    let mut result = dedup::image_result(&call, bytes.clone());
    if durable {
        let mut store = BlobStore::new(&h.session_runtime.state_dir);
        let (_, blob) = put_fixture(&mut store, "fixture/session", "fixture", &bytes, 1);
        let image = result.provider_content[0].inline_image().expect("image");
        result.provider_content = vec![ToolResultContentPart::ImageReference(
            tau_proto::ImageReference {
                blob,
                media_type: image.media_type,
                width: image.width,
                height: image.height,
                detail: image.detail,
            },
        )];
    }
    h.handle_extension_event_inner(
        &crate::test_connection_id("reader"),
        Event::ToolResultReported(result),
    )
    .expect("report");
}

#[test]
fn print_image_orders_labels_and_isolates_queued_snippets() {
    let temp = TempDir::new().expect("state");
    let (mut h, prompt) = fixture(temp.path(), false, true);
    batch(
        &mut h,
        &prompt,
        &[
            (
                "outer",
                "main",
                r#"
show = print_image
print('a')
assert show('key', mode='overview', region=None) is None
print('b')
for i in range(3):
    show(key='key')
try:
    show('limit')
except RuntimeError:
    print('limit')
"#,
            ),
            ("next", "main", "print('done')"),
        ],
    );
    for _ in 0..4 {
        callback(&mut h);
        report(&mut h, false);
    }
    drive(&mut h, 2);
    let events = loaded_agent_events(&h, "s1");
    let mut results = events.iter().filter_map(|e| match e {
        Event::ProviderToolResult(r) => Some(r),
        _ => None,
    });
    let outer = results.next().expect("outer");
    assert_eq!(outer.call_id.as_str(), "outer");
    assert_eq!(outer.tool_type, tau_proto::ToolType::Custom);
    assert_eq!(outer.provider_content.len(), 4);
    assert_eq!(
        outer.result.as_text(),
        Some("a\n[image 1]\nb\n[image 2]\n[image 3]\n[image 4]\nlimit\nNone")
    );
    let next = results.next().expect("queued snippet");
    assert_eq!(next.call_id.as_str(), "next");
    assert!(next.provider_content.is_empty());
    assert!(results.next().is_none());
    h.shutdown().expect("shutdown");
}

#[test]
fn print_image_rechecks_grants_and_discards_prior_images_on_exception() {
    let temp = TempDir::new().expect("state");
    let (mut h, prompt) = fixture(temp.path(), false, true);
    batch(
        &mut h,
        &prompt,
        &[(
            "outer",
            "main",
            r#"
try:
    print_image('bad', region=2)
except RuntimeError:
    print('bad crop')
print_image('valid')
print_image('revoked')
"#,
        )],
    );
    callback(&mut h);
    assert!(nested_calls(&h, "outer", "read_image").is_empty());
    callback(&mut h);
    report(&mut h, false);
    for model in h.provider_runtime.model_info.values_mut() {
        model.tags.clear();
    }
    drive(&mut h, 1);
    assert_eq!(nested_calls(&h, "outer", "read_image").len(), 1);
    assert!(loaded_agent_events(&h, "s1").iter().any(|e| matches!(e,
        Event::ProviderToolError(r) if r.call_id.as_str() == "outer"
        && r.message.contains("bad crop\n[image 1]")
        && r.message.contains("images omitted")
    )));
    h.shutdown().expect("shutdown");
}

#[test]
fn cancelling_print_image_releases_worker_and_discards_late_preparation() {
    let temp = TempDir::new().expect("state");
    let (mut h, prompt) = fixture(temp.path(), true, true);
    batch(
        &mut h,
        &prompt,
        &[
            ("outer", "main", "print_image('key')"),
            ("next", "main", "'resumed'"),
        ],
    );
    callback(&mut h);
    report(&mut h, true);
    let cid = ensure_test_user_agent(&mut h);
    h.publish_tool_cancel_request_for(&cid, None, "outer".into())
        .expect("cancel");
    h.process_tool_cancellation_deadlines(Instant::now());
    drive(&mut h, 2);
    let events = loaded_agent_events(&h, "s1");
    assert!(
        events
            .iter()
            .any(|e| matches!(e,Event::ToolCancelled(r) if r.call_id.as_str()=="outer"))
    );
    assert!(events.iter().any(|e| matches!(e,
        Event::ProviderToolResult(r) if r.call_id.as_str() == "next" && r.provider_content.is_empty()
    )));
    h.shutdown().expect("shutdown");
}

#[test]
fn print_image_survives_background_selection_before_or_during_verification() {
    for before in [true, false] {
        let temp = TempDir::new().expect("state");
        let (mut h, prompt) = fixture(temp.path(), true, true);
        batch(
            &mut h,
            &prompt,
            &[("outer", "main", "print_image('key')\nprint('x' * 30000)")],
        );
        if !before {
            callback(&mut h);
            report(&mut h, true);
        }
        h.process_background_deadlines_at(Instant::now() + Duration::from_secs(120));
        if before {
            callback(&mut h);
            report(&mut h, true);
        }
        drive(&mut h, 1);
        let events = loaded_agent_events(&h, "s1");
        assert!(events.iter().any(|e| matches!(e,
            Event::ProviderToolResult(r) if r.kind == tau_proto::ToolResultKind::BackgroundPlaceholder
                && r.provider_content.is_empty()
        )));
        let mut completions = events.iter().filter_map(|e| match e {
            Event::ToolBackgroundResult(r) => Some(r),
            _ => None,
        });
        let result = completions.next().expect("completion");
        assert_eq!(result.call_id.as_str(), "outer");
        assert!(matches!(
            result.provider_content.as_slice(),
            [ToolResultContentPart::ImageReference(_)]
        ));
        assert!(
            result
                .result
                .as_text()
                .expect("text")
                .starts_with("Print truncated")
        );
        assert!(completions.next().is_none());
        h.shutdown().expect("shutdown");
    }
}

#[test]
fn print_image_requires_background_capability_even_before_backgrounding() {
    let temp = TempDir::new().expect("state");
    let (mut h, prompt) = fixture(temp.path(), false, false);
    assert_snippet(
        &mut h,
        &prompt,
        "try:\n print_image('key')\nexcept RuntimeError:\n caught=True\nassert caught\n'denied'",
        "denied",
    );
    assert!(nested_calls(&h, "outer", "read_image").is_empty());
    h.shutdown().expect("shutdown");
}
