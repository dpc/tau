//! Canonical text interception must retain extension authority, not stale
//! media.

use tau_proto::{ContextAuthority, ContextRole, InternalPromptContent, TrustedInternalSpan};

use super::*;

fn recording() -> InternalPromptContent {
    let turn = tau_proto::CapturedTurn::new(
        "fallback".into(),
        ["Alice", "Bob"]
            .map(|speaker| {
                tau_proto::ContextMessage::builder("hello")
                    .custom_attribute("speaker", speaker)
                    .expect("speaker")
            })
            .into(),
    )
    .expect("turn");
    InternalPromptContent::CapturedTurn(turn)
        .with_audio(tau_proto::AudioReference {
            blob: tau_proto::BlobDescriptor::from_bytes(
                b"OggS...",
                tau_proto::BlobIdentity::anonymous(),
            )
            .expect("clip"),
        })
        .expect("recording")
}

#[test]
fn captured_rewrites_cover_the_entire_body_at_both_dispatch_cuts() {
    let content = recording();
    let original = content.render();
    let longer = "x".repeat(original.len() + 5);
    let crossing = format!("{}é", "x".repeat(original.len() - 1));
    for active in [false, true] {
        for text in ["redacted", &longer, &crossing, ""] {
            check_rewrite(&content, active, false, &[text], None);
        }
        check_rewrite(&content, active, false, &["short", &original], None);
        check_rewrite(&content, active, false, &[&original], None);
    }
}

#[test]
fn rewritten_notice_retains_system_authority_and_timer_provenance() {
    let notice = InternalPromptContent::Notice(tau_proto::ContextNotice::builder("wake"));
    let longer = "n".repeat(notice.render().len() + 10);
    for timer in [false, true] {
        for text in ["short", &longer] {
            check_rewrite(&notice, false, timer, &[text], None);
        }
    }
}

#[test]
fn interceptor_cannot_edit_even_a_correctly_resized_span() {
    let content = recording();
    for active in [false, true] {
        for forge in [
            (|s| s[0].end = 5) as fn(&mut Vec<TrustedInternalSpan>),
            |s| s[0].authority = ContextAuthority::System,
            |s| s[0].envelope = None,
            |s| s.push(s[0]),
        ] {
            check_rewrite(&content, active, false, &["short"], Some(forge));
        }
    }
}

fn check_rewrite(
    content: &InternalPromptContent,
    active: bool,
    timer: bool,
    edits: &[&str],
    forge: Option<fn(&mut Vec<TrustedInternalSpan>)>,
) {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path()).expect("harness");
    connect_ready_configured_extension(&mut h, "capture", "capture", tau_proto::ClientKind::Tool);
    for model in h.provider_runtime.model_info.values_mut() {
        model
            .tags
            .push(tau_proto::ModelTag::new(tau_proto::AUDIO_RESULTS_TAG));
    }
    for connection in h.provider_runtime.model_routes.values() {
        h.runtime_io
            .bus
            .set_protocol_version(connection, tau_proto::ProtocolVersion::new(29, 52));
    }
    let cid = ensure_test_user_agent(&mut h);
    let id = durable_agent_id_for_conversation(&h, &cid);
    if active {
        submit_authenticated_ui_prompt(
            &mut h,
            id.clone(),
            "prior work",
            tau_proto::PromptMessageClass::User,
        )
        .expect("prior work");
    }
    let interceptors = edits
        .iter()
        .enumerate()
        .map(|(i, &text)| {
            let name = format!("editor-{i}");
            let frames = connect_test_tool(&mut h, &name);
            h.handle_extension_event(
                &name,
                TestProtocolItem::Message(TestMessage::Intercept(Intercept {
                    selectors: vec![EventSelector::Exact(if active {
                        tau_proto::EventName::AGENT_PROMPT_STEERED
                    } else {
                        tau_proto::EventName::AGENT_PROMPT_SUBMITTED
                    })],
                    priority: InterceptionPriority::new(0),
                })),
            )
            .expect("register");
            (name, frames, text)
        })
        .collect::<Vec<_>>();
    h.handle_extension_event(
        "capture",
        TestProtocolItem::Event(Event::ExtInternalPromptSubmitRequest(
            tau_proto::ExtInternalPromptSubmitRequest {
                agent_id: id.clone(),
                ctx_id: Some("capture-id".into()),
                activation_kind: timer.then_some(tau_proto::InternalPromptActivationKind::Timer),
                delivery_delay: Some(Duration::ZERO),
                content: content.clone(),
            },
        )),
    )
    .expect("submit");
    if active {
        let first = read_nth_prompt_created(&h, 0);
        h.handle_provider_response_finished(provider_tool_response(
            &first,
            "capture-tool",
            "unregistered_capture_tool",
            CborValue::Map(Vec::new()),
        ))
        .expect("continue");
    }

    let span = |text: &str| TrustedInternalSpan {
        authority: content.authority(),
        envelope: Some(tau_proto::SemanticEnvelope::ExtensionOutput),
        start: 0,
        end: u32::try_from(text.len()).expect("short body"),
    };
    let original = content.render();
    let mut expected = original.as_str();
    let mut retained = Some(content);
    for (name, frames, replacement) in interceptors {
        let mut event = intercepted_payload(&frames).0;
        let (text, spans, metadata) = match &mut event {
            Event::AgentPromptSubmitted(p) => (
                &mut p.text,
                &mut p.trusted_internal_spans,
                &p.internal_content,
            ),
            Event::AgentPromptSteered(p) => (
                &mut p.text,
                &mut p.trusted_internal_spans,
                &p.internal_content,
            ),
            _ => panic!("expected canonical prompt"),
        };
        assert_eq!(text, expected);
        assert_eq!(spans.as_slice(), [span(expected)]);
        assert_eq!(metadata.is_some(), retained.is_some());
        assert!(
            metadata
                .as_ref()
                .and_then(InternalPromptContent::audio)
                .is_none()
        );
        *text = replacement.to_owned();
        if let Some(forge) = forge {
            forge(spans);
        } else if replacement != expected {
            expected = replacement;
            retained = None;
        }
        h.handle_extension_event(
            &name,
            TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
                action: InterceptAction::Pass(Some(Box::new(event))),
            })),
        )
        .expect("reply");
    }

    assert!(
        h.prompt_coordination
            .prompt_runtime
            .pending_publish_completions
            .is_empty()
    );
    assert_eq!(
        event_log_count(
            &h,
            |e| matches!(e, Event::HarnessNotice(n) if n.kind == tau_proto::notice_kind::HARNESS_FAILURE)
        ),
        0
    );
    let records = h
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(&id)
        .expect("records");
    let facts = records
        .iter()
        .filter_map(|r| match &r.event {
            Event::AgentPromptSubmitted(p) if !active => Some((
                p.text.as_str(),
                p.trusted_internal_spans.as_slice(),
                p.internal_content.as_ref(),
            )),
            Event::AgentPromptSteered(p) if active => Some((
                p.text.as_str(),
                p.trusted_internal_spans.as_slice(),
                p.internal_content.as_ref(),
            )),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(facts, [(expected, [span(expected)].as_slice(), retained)]);
    let cold = tau_core::AgentTree::try_from_events(id.clone(), &records).expect("cold replay");
    assert_eq!(
        &cold,
        h.session_runtime
            .agent_store
            .agent(id.as_str())
            .expect("live tree")
    );

    let prompt = read_nth_prompt_created(&h, usize::from(active));
    let audio = retained.and_then(InternalPromptContent::audio);
    assert_eq!(prompt.context.has_audio(), audio.is_some());
    let frame = if timer {
        "timer_fired"
    } else {
        "extension_output"
    };
    let body = if expected.is_empty() {
        String::new()
    } else {
        format!("<{frame} publisher=\"capture\">\n{expected}\n</{frame}>")
    };
    let expected_media = audio
        .cloned()
        .map(tau_proto::ToolResultContentPart::AudioReference);
    let mut count = 0;
    for item in prompt.context.flatten_iter() {
        let ContextItem::Message(m) = item else {
            continue;
        };
        for part in &m.content {
            let ContentPart::Text { text } = part else {
                continue;
            };
            assert!(!text.contains("[audio omitted: unsupported provider route]"));
            if text.contains("publisher=\"capture\"") || text.is_empty() {
                count += 1;
                assert_eq!(without_context_time(text), body);
                assert_eq!(m.role, ContextRole::from(content.authority()));
                assert_eq!(m.provider_content, expected_media.as_slice());
            }
        }
    }
    assert_eq!(count, 1);
}
