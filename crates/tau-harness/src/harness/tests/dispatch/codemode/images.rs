//! Real worker callbacks through the configured utility report boundary.
use tau_proto::{InputModality, ToolResultContentPart};

use super::*;

mod custody;
use crate::blob_store::{BlobStore, put_fixture};
use crate::harness::tests::dedup;

pub(super) fn fixture(
    dir: &std::path::Path,
    durable: bool,
    capable: bool,
) -> (Harness, AgentPromptCreated) {
    media_fixture(dir, durable, capable, false, Codemode::ExecOnly)
}

fn media_fixture(
    dir: &std::path::Path,
    durable: bool,
    capable: bool,
    scheme: bool,
    mode: Codemode,
) -> (Harness, AgentPromptCreated) {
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
    enable_worker(&mut h, mode);
    connect_ready_configured_extension(&mut h, "reader", "reader", tau_proto::ClientKind::Tool);
    for model in h.provider_runtime.model_info.values_mut() {
        model.input_modalities.push(InputModality::Image);
        model.tool_result_modalities.push(InputModality::Image);
        if capable {
            model.supported_tool_types.push(tau_proto::ToolType::Custom);
            model
                .tags
                .push(tau_proto::ModelTag::new(tau_proto::AUDIO_RESULTS_TAG));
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
    let mut audio = shared_test_tool_spec("read_audio");
    audio.tags = ["blob:read:audio", "provider-content:audio"]
        .map(tau_proto::ToolTag::new)
        .to_vec();
    audio.background_support = Some(tau_proto::BackgroundSupport::Never);
    audio.parameters = Some(
        serde_json::json!({"type":"object","properties":{"key":{"type":"string"}},"required":["key"]}),
    );
    h.tool_routing
        .registry
        .register(&crate::test_connection_id("reader"), audio);
    let model = h.config.selected_model.as_ref().expect("model");
    let available =
        h.gather_effective_tool_specs_for_role_model(&h.config.selected_role, Some(model));
    assert_eq!(
        available
            .iter()
            .any(|tool| tool.name.as_str() == "read_audio"),
        capable
    );
    if scheme {
        scheme::add_scheme(&mut h, false, false);
        let cid = ensure_test_user_agent(&mut h);
        scheme::select(&mut h, &cid, "test/scheme");
    }
    let prompt = start_exec_prompt(&mut h, true);
    if mode == Codemode::Hybrid {
        return (h, prompt);
    }
    assert!(!prompt.system_prompt.contains("`audio(key)`"));
    assert!(!prompt.tools.iter().any(|s| s.name.as_str() == "read_audio"));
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
    assert!(!prompt.system_prompt.contains("print_image("));
    assert_eq!(
        prompt
            .system_prompt
            .lines()
            .any(|l| l.starts_with("More families:") && l.contains("media")),
        capable
    );
    (h, prompt)
}

pub(super) fn report(h: &mut Harness, durable: bool) {
    let call = nested_calls(h, "outer", "read_image")
        .pop()
        .expect("private call");
    let result = prepared_result(h, call, durable, dedup::encoded_test_png());
    send_report(h, result);
}

fn prepared_result(h: &Harness, call: ToolCallId, durable: bool, bytes: Vec<u8>) -> ToolResult {
    assert_eq!(
        h.tool_routing.tool_runtime.pending_tools[&call].image_storage,
        if durable {
            tau_proto::PreparedImageStorage::Blob
        } else {
            tau_proto::PreparedImageStorage::Inline
        },
        "prepared-image storage must agree with the producer fixture",
    );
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
    result
}

fn send_report(h: &mut Harness, result: ToolResult) {
    h.handle_extension_event_inner(
        &crate::test_connection_id("reader"),
        Event::ToolResultReported(result),
    )
    .expect("report");
}

#[test]
fn image_helper_terminal_displays_only_the_original_blob_locator() {
    let original = "tau-blob:0123456789abcdef01234567";
    for durable in [false, true] {
        let temp = TempDir::new().expect("state");
        let (mut h, prompt) = fixture(temp.path(), durable, true);
        let sink = connect_test_client(&mut h, "media-ui", tau_proto::ClientKind::Ui);
        let client = crate::test_connection_id("media-ui");
        h.runtime_io
            .bus
            .set_protocol_version(&client, tau_proto::PROTOCOL_VERSION);
        h.complete_subscription(
            &client,
            Vec::new(),
            vec![EventSelector::Exact(
                tau_proto::EventName::TOOL_RESULT_DISPLAY,
            )],
        )
        .expect("subscribe");
        drive_harness_until_history_complete(&mut h);
        let code = format!("image('<{original}>')");
        batch(&mut h, &prompt, &[("outer", "main", &code)]);
        callback(&mut h);
        let child = nested_calls(&h, "outer", "read_image")
            .pop()
            .expect("private call");
        let mut result = prepared_result(&h, child.clone(), durable, dedup::encoded_test_png());
        let utility_locator = match &result.provider_content[0] {
            ToolResultContentPart::ImageReference(part) => tau_proto::blob_uri(&part.blob.key),
            _ => "tau-blob:fedcba9876543210fedcba98".to_owned(),
        };
        assert_ne!(utility_locator, original);
        result.display = Some(tau_proto::ToolUseState {
            args: utility_locator.clone(),
            info_chips: vec![utility_locator],
            ..Default::default()
        });
        send_report(&mut h, result);
        drive(&mut h, 1);
        let displays: Vec<_> = sink
            .lock()
            .expect("deliveries")
            .iter()
            .filter_map(|frame| match frame.frame.delivered_event()? {
                Event::ToolResultDisplay(result) if result.call_id == child => {
                    result.display.clone()
                }
                _ => None,
            })
            .collect();
        let [display] = displays.as_slice() else {
            panic!("expected one media helper terminal display, got {displays:?}");
        };
        assert_eq!(display.args, original);
        assert_eq!(display.status_text, "ok");
        assert!(display.info_chips.is_empty());
        assert!(display.payload.is_none());
        h.shutdown().expect("shutdown");
    }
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
show = image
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
        Some("a\n[image 1]\nb\n[image 2]\n[image 3]\n[image 4]\nlimit\n")
    );
    let next = results.next().expect("queued snippet");
    assert_eq!(next.call_id.as_str(), "next");
    assert!(next.provider_content.is_empty());
    assert!(results.next().is_none());
    h.shutdown().expect("shutdown");
}

#[test]
fn media_helper_reports_only_bounded_failures_and_numbers_successes() {
    let temp = TempDir::new().expect("state");
    let (mut h, prompt) = fixture(temp.path(), false, true);
    batch(
        &mut h,
        &prompt,
        &[(
            "outer",
            "main",
            r#"
def reject(helper, reason):
    try:
        helper('key')
    except RuntimeError as exc:
        assert str(exc) == reason, str(exc)
        return
    assert False, 'expected media error'

reject(image, 'media blob not found')
image('valid')
reject(image, 'media reader busy; try again')
reject(image, 'invalid image crop region')
reject(image, 'image crop is outside the oriented source')
reject(image, 'media exceeds an inspection size limit')
reject(image, 'could not decode or prepare image')
reject(image, 'media preparation failed')
reject(audio, 'unsupported audio format')
audio('valid')
print('recovered', end='')
"#,
        )],
    );
    let report_error = |h: &mut Harness, tool, message| {
        callback(h);
        let child = nested_calls(h, "outer", tool).pop().expect("media child");
        let mut error = tool_error(child.as_str(), tool, message);
        error.details = Some(CborValue::Text("private child details".into()));
        error.display = Some(tau_proto::ToolUseState {
            status_text: "private display text".into(),
            ..Default::default()
        });
        h.handle_extension_event_inner(
            &crate::test_connection_id("reader"),
            Event::ToolErrorReported(error),
        )
        .expect("error report");
    };
    report_error(&mut h, "read_image", "media-blob-not-found");
    callback(&mut h);
    report(&mut h, false);
    for message in [
        "media-read-busy",
        "invalid-image-region",
        "image-region-out-of-bounds",
        "media-source-limit-exceeded",
        "image-decode-failed",
        "image-decode-failed: /private/image",
    ] {
        report_error(&mut h, "read_image", message);
    }
    report_error(&mut h, "read_audio", "unsupported-audio-format");
    callback(&mut h);
    let child = nested_calls(&h, "outer", "read_audio")
        .pop()
        .expect("audio child");
    let mut result = final_tool_result(child.as_str(), "read_audio", "audio/ogg");
    result.provider_content = vec![ToolResultContentPart::Audio(tau_proto::AudioContent {
        data: b"OggS\0OpusHead".as_slice().into(),
    })];
    send_report(&mut h, result);
    drive(&mut h, 1);
    let events = loaded_agent_events(&h, "s1");
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, Event::ProviderToolError(_)))
    );
    let outer = events
        .iter()
        .find_map(|e| match e {
            Event::ProviderToolResult(result) if result.call_id.as_str() == "outer" => Some(result),
            _ => None,
        })
        .expect("successful outer result");
    assert!(matches!(
        outer.provider_content.as_slice(),
        [
            ToolResultContentPart::Image(_),
            ToolResultContentPart::Audio(_)
        ]
    ));
    assert_eq!(
        outer.result.as_text(),
        Some("[image 1]\n[audio 2]\nrecovered")
    );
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
        && r.message.contains("media omitted")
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
fn background_media_waits_for_source_and_rechecks_authority_on_return() {
    for revoke in [false, true] {
        let temp = TempDir::new().expect("state");
        let (mut h, prompt) = fixture(temp.path(), true, true);
        let cid = ensure_test_user_agent(&mut h);
        batch(
            &mut h,
            &prompt,
            &[(
                "outer",
                "main",
                "image('key')\nprint('completed')\nprint('x' * 30000)",
            )],
        );
        callback(&mut h);
        h.process_background_deadlines_at(Instant::now() + Duration::from_secs(120));
        tool_output::finish_stream_continuation(&mut h, &cid);
        let branch = h.selected_head_for_agent(&cid).expect("branch");
        tool_output::stream_navigate(&mut h, &cid, tau_proto::AgentHead::Root);
        assert_eq!(
            h.selected_head_for_agent(&cid),
            Some(tau_proto::AgentHead::Root)
        );
        report(&mut h, true);
        drive(&mut h, 1);
        if revoke {
            h.handle_disconnect(&crate::test_connection_id("reader"));
        }
        h.handle_publication_capacity_ready();
        assert!(
            h.tool_routing
                .tool_runtime
                .retained_terminals
                .contains_key("outer")
        );
        assert!(!loaded_agent_events(&h, "s1").iter().any(|e| matches!(
            e,
            Event::ToolBackgroundResult(_) | Event::ToolBackgroundError(_)
        )));
        tool_output::stream_navigate(&mut h, &cid, branch);
        h.handle_publication_capacity_ready();
        h.handle_publication_capacity_ready();
        let events = loaded_agent_events(&h, "s1");
        let mut terminals = events.iter().filter(|e| {
            matches!(
                e,
                Event::ToolBackgroundResult(_) | Event::ToolBackgroundError(_)
            )
        });
        let text = match terminals.next().expect("terminal") {
            Event::ToolBackgroundResult(r) if !revoke => {
                assert!(matches!(
                    r.provider_content.as_slice(),
                    [ToolResultContentPart::ImageReference(_)]
                ));
                r.result.as_text()
            }
            Event::ToolBackgroundError(e) if revoke => {
                assert!(e.message.starts_with("exec media omitted"));
                e.details.as_ref().and_then(|details| details.as_text())
            }
            _ => panic!("wrong background outcome"),
        }
        .expect("bounded snippet output");
        assert!(text.starts_with("Print truncated"));
        assert!(text.len() <= 16 * 1024);
        assert_eq!(text.matches("completed").count(), 1);
        assert!(terminals.next().is_none());
        assert!(
            !h.tool_routing
                .tool_runtime
                .pending_background_completions
                .contains_key("outer")
        );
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
        "try:\n print_image('key')\nexcept RuntimeError:\n caught=True\nassert caught\nprint('denied', end='')",
        "denied",
    );
    assert!(nested_calls(&h, "outer", "read_image").is_empty());
    h.shutdown().expect("shutdown");
}

/// An audio callback owns one private read; only the outer terminal carries the
/// prepared media.
#[test]
fn audio_helper_gates_private_reads_and_preserves_background_ownership() {
    let temp = TempDir::new().expect("state");
    let (mut h, prompt) = fixture(temp.path(), false, false);
    assert_snippet(
        &mut h,
        &prompt,
        "try:\n audio('key')\nexcept RuntimeError:\n caught=True\nassert caught\nprint('denied', end='')",
        "denied",
    );
    assert!(nested_calls(&h, "outer", "read_audio").is_empty());
    h.shutdown().expect("shutdown");

    for durable in [false, true] {
        let temp = TempDir::new().expect("state");
        let (mut h, prompt) = fixture(temp.path(), durable, true);
        batch(
            &mut h,
            &prompt,
            &[("outer", "main", "assert audio(key='key') is None")],
        );
        callback(&mut h);
        let call = nested_calls(&h, "outer", "read_audio")
            .pop()
            .expect("private audio");
        let clip = b"OggS\0OpusHead".to_vec();
        let part = if durable {
            h.process_background_deadlines_at(Instant::now() + Duration::from_secs(120));
            let mut store = BlobStore::new(&h.session_runtime.state_dir);
            let (_, blob) = put_fixture(&mut store, "fixture/session", "fixture", &clip, 1);
            ToolResultContentPart::AudioReference(tau_proto::AudioReference { blob })
        } else {
            ToolResultContentPart::Audio(tau_proto::AudioContent { data: clip.into() })
        };
        let mut result = final_tool_result(call.as_str(), "read_audio", "audio/ogg");
        result.provider_content = vec![part.clone()];
        h.handle_extension_event_inner(
            &crate::test_connection_id("reader"),
            Event::ToolResultReported(result),
        )
        .expect("report");
        drive(&mut h, 1);
        let events = loaded_agent_events(&h, "s1");
        let outputs: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                Event::ProviderToolResult(r) if r.kind == tau_proto::ToolResultKind::Final => {
                    Some((&r.call_id, &r.provider_content, &r.result, false))
                }
                Event::ToolBackgroundResult(r) => {
                    Some((&r.call_id, &r.provider_content, &r.result, true))
                }
                _ => None,
            })
            .collect();
        assert_eq!(outputs.len(), 1);
        let (id, parts, text, background) = outputs[0];
        assert_eq!(id.as_str(), "outer");
        assert_eq!(background, durable);
        assert_eq!(parts.as_slice(), [part]);
        assert!(text.as_text().expect("text").contains("[audio 1]"));
        h.shutdown().expect("shutdown");
    }
}

#[test]
fn discovery_describes_helpers_only_while_granted() {
    for scheme in [false, true] {
        let dir = TempDir::new().expect("state");
        let (mut h, prompt) = media_fixture(dir.path(), false, true, scheme, Codemode::ExecOnly);
        let code = if scheme {
            r#"(wait ((import-tool "functions" "tool") 'query "media"))"#
        } else {
            "print(await tools.tool(query='media'), end='')"
        };
        batch(&mut h, &prompt, &[("outer", "main", code)]);
        let result = snippet_result(&mut h);
        let text = result.as_text().expect("media guidance");
        assert!(
            text.contains(if scheme {
                "(print-image key)"
            } else {
                "print_image(key"
            }),
            "{text}"
        );
        assert!(
            text.contains("8 MiB") && text.contains("whole file") && text.contains("four media"),
            "{text}"
        );
        assert!(!text.contains("view_image") && !text.contains("read_audio"));
        let next = read_nth_prompt_created(&h, 1);
        assert!(
            h.tool_routing
                .registry
                .unregister(&crate::test_connection_id("reader"), "read_audio")
        );
        batch(&mut h, &next, &[("revoked", "main", code)]);
        let result = snippet_result_for(&mut h, "revoked");
        let text = result.as_text().expect("image guidance");
        assert!(text.contains("PNG") && !text.contains("audio"), "{text}");
        h.shutdown().expect("shutdown");
    }
}

#[test]
fn hybrid_media_instructions_remain_live() {
    let dir = TempDir::new().expect("state");
    let (mut h, prompt) = media_fixture(dir.path(), false, true, false, Codemode::Hybrid);
    assert!(prompt.system_prompt.contains("`audio(key)`"));
    let cid = prompt.agent_id.clone();
    pressure::finish(&mut h, prompt);
    assert!(
        h.tool_routing
            .registry
            .unregister(&crate::test_connection_id("reader"), "read_audio")
    );
    h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("next".into()))
        .expect("dispatch");
    let next = read_nth_prompt_created(&h, 1);
    assert!(!next.system_prompt.contains("`audio(key)`"));
    assert!(next.system_prompt.contains("print_image("));
    assert!(
        !next
            .context
            .flatten()
            .iter()
            .filter_map(text_part)
            .any(|s| s.contains("Current media helpers"))
    );
    h.shutdown().expect("shutdown");
}
