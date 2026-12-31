//! Race private media verification against cancellation and terminal
//! publication.

use std::io::Cursor;

use tau_proto::EventName;

use super::*;
use crate::harness::tests::image_admission::ImagePause;
use crate::image_verification::ImageVerificationCut;

/// Private terminals are live facts, not agent history.
fn observe(h: &mut Harness) -> impl Fn(&ToolCallId) -> Vec<EventName> + use<> {
    let live = connect_test_tool(h, "media-observer");
    let observer = crate::test_connection_id("media-observer");
    h.runtime_io
        .bus
        .set_protocol_version(&observer, tau_proto::PROTOCOL_VERSION);
    h.complete_subscription(
        &observer,
        Vec::new(),
        [
            EventName::PROVIDER_TOOL_RESULT,
            EventName::PROVIDER_TOOL_ERROR,
            EventName::TOOL_CANCELLED,
        ]
        .map(EventSelector::Exact)
        .to_vec(),
    )
    .expect("subscribe");
    move |id| {
        live.lock()
            .expect("events")
            .iter()
            .filter_map(|frame| match peel_inner_event(&frame.frame)? {
                Event::ProviderToolResult(r) if &r.call_id == id => {
                    Some(EventName::PROVIDER_TOOL_RESULT)
                }
                Event::ProviderToolError(e) if &e.call_id == id => {
                    Some(EventName::PROVIDER_TOOL_ERROR)
                }
                Event::ToolCancelled(c) if &c.call_id == id => Some(EventName::TOOL_CANCELLED),
                _ => None,
            })
            .collect()
    }
}

fn drain_verification(h: &mut Harness) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let event = h.recv_event_until(deadline).expect("image completion");
        let found = matches!(
            event,
            HarnessEvent::Command(HarnessCommand::ImageVerificationCompleted(_))
        );
        h.handle_runtime_event(event, &mut 0).expect("ingress");
        if found {
            return;
        }
    }
}

#[test]
fn missing_prepared_media_does_not_consume_first_label() {
    let temp = TempDir::new().expect("state");
    let (mut h, prompt) = fixture(temp.path(), true, true);
    batch(
        &mut h,
        &prompt,
        &[(
            "outer",
            "main",
            r#"
caught = False
try:
    image('missing')
except RuntimeError as exc:
    assert str(exc) == 'prepared media or durable transcript is unavailable', str(exc)
    caught = True
assert caught, 'expected missing prepared blob error'
image('valid')
"#,
        )],
    );
    callback(&mut h);
    let child = nested_calls(&h, "outer", "read_image")
        .pop()
        .expect("private call");
    let mut result = prepared_result(&h, child, true, dedup::encoded_test_png());
    let ToolResultContentPart::ImageReference(part) = &mut result.provider_content[0] else {
        panic!("prepared reference");
    };
    part.blob.key = tau_proto::BlobKey::parse("0123456789abcdef01234567").expect("absent key");
    send_report(&mut h, result);
    callback(&mut h);
    report(&mut h, true);
    drive(&mut h, 1);
    let events = loaded_agent_events(&h, "s1");
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, Event::ProviderToolError(_)))
    );
    assert!(events.iter().any(|e| matches!(e,
        Event::ProviderToolResult(r) if r.call_id.as_str() == "outer"
            && matches!(r.provider_content.as_slice(), [ToolResultContentPart::ImageReference(_)])
            && r.result.as_text() == Some("[image 1]\n")
    )));
    h.shutdown().expect("shutdown");
}

#[test]
fn interrupted_verification_frees_nested_slot_before_physical_completion() {
    for (cut, expiry) in [
        (ImageVerificationCut::Guarded, false),
        (ImageVerificationCut::Validated, true),
    ] {
        let temp = TempDir::new().expect("state");
        let (mut h, prompt) = fixture(temp.path(), true, true);
        h.runtime_io.codemode.set_nested_call_limit_for_test(1);
        let terminals = observe(&mut h);
        batch(
            &mut h,
            &prompt,
            &[
                ("outer", "main", "image('first')\nimage('second')"),
                ("next", "main", "image('third')"),
            ],
        );
        callback(&mut h);
        report(&mut h, true);
        callback(&mut h);
        let child = nested_calls(&h, "outer", "read_image")
            .pop()
            .expect("second child");
        let pause = ImagePause::install_on(&mut h, cut);
        report(&mut h, true);
        pause.wait();
        if expiry {
            let cid = ensure_test_user_agent(&mut h);
            h.publish_tool_cancel_request_for(&cid, None, "outer".into())
                .expect("cancel");
            h.process_tool_cancellation_deadlines(Instant::now());
        } else {
            h.publish_event(
                Some(crate::harness::harness_connection_id()),
                Event::ToolCancelRequest(tau_proto::ToolCancelRequest {
                    target_call_id: "outer".into(),
                }),
            );
        }
        assert_eq!(terminals(&child), [EventName::TOOL_CANCELLED]);
        assert!(!h.is_running_tool_call(&child));
        drive(&mut h, 1);
        assert!(loaded_agent_events(&h, "s1").iter().any(|e| matches!(e,
            Event::ToolCancelled(c) if c.call_id.as_str() == "outer"
                && c.output.as_deref().is_some_and(|s| s.contains("[media omitted]"))
        )));
        callback(&mut h);
        let next = nested_calls(&h, "next", "read_image")
            .pop()
            .expect("successor dispatched");
        pause.release();
        drain_verification(&mut h);
        assert_eq!(terminals(&child), [EventName::TOOL_CANCELLED]);

        let mut png = Cursor::new(Vec::new());
        image::DynamicImage::new_rgba8(2, 2)
            .write_to(&mut png, image::ImageFormat::Png)
            .expect("encode");
        let result = prepared_result(&h, next, true, png.into_inner());
        let expected = result.provider_content.clone();
        send_report(&mut h, result);
        drive(&mut h, 1);
        assert!(loaded_agent_events(&h, "s1").iter().any(|e| matches!(e,
            Event::ProviderToolResult(r) if r.call_id.as_str() == "next"
                && r.provider_content == expected
                && r.result.as_text() == Some("[image 1]\n")
        )));
        h.shutdown().expect("shutdown");
    }
}

fn intercept(h: &mut Harness, names: Vec<EventName>) {
    connect_test_tool(h, "hold");
    h.handle_extension_event(
        "hold",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: names.into_iter().map(EventSelector::Exact).collect(),
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("intercept");
}

fn pass(h: &mut Harness) {
    h.handle_extension_event(
        "hold",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(None),
        })),
    )
    .expect("release");
}

#[test]
fn first_private_terminal_wins_over_disconnect_or_verification() {
    enum First {
        Disconnect,
        Error,
        Success,
    }
    for first in [First::Disconnect, First::Error, First::Success] {
        let temp = TempDir::new().expect("state");
        let (mut h, prompt) = fixture(temp.path(), true, true);
        let terminals = observe(&mut h);
        batch(
            &mut h,
            &prompt,
            &[(
                "outer",
                "main",
                "try:\n    image('key')\nexcept RuntimeError:\n    print('caught')\nprint('completed', end='')",
            )],
        );
        callback(&mut h);
        let child = nested_calls(&h, "outer", "read_image")
            .pop()
            .expect("child");
        let pause = ImagePause::install_on(&mut h, ImageVerificationCut::Validated);
        report(&mut h, true);
        pause.wait();
        let expected = if matches!(first, First::Success) {
            EventName::PROVIDER_TOOL_RESULT
        } else {
            EventName::PROVIDER_TOOL_ERROR
        };
        intercept(&mut h, vec![expected.clone()]);
        let source = crate::test_connection_id("reader");
        match first {
            First::Disconnect => h.handle_disconnect(&source),
            First::Error => h
                .handle_extension_event_inner(
                    &source,
                    Event::ToolErrorReported(tool_error(&child, "read_image", "failed")),
                )
                .expect("utility error"),
            First::Success => {
                pause.release();
                drain_verification(&mut h);
            }
        }
        assert!(h.runtime_io.publication.pending_intercept.is_some());
        if matches!(first, First::Success) {
            h.handle_disconnect(&source);
        } else {
            pause.release();
            drain_verification(&mut h);
        }
        assert!(terminals(&child).is_empty());
        pass(&mut h);
        assert!(h.runtime_io.publication.pending_intercept.is_none());
        assert_eq!(terminals(&child), [expected]);
        assert!(
            !h.runtime_io
                .publication
                .disconnect_terminals
                .contains(&child)
        );
        drive(&mut h, 1);
        let events = loaded_agent_events(&h, "s1");
        if matches!(first, First::Success) {
            assert!(events.iter().any(|e| matches!(e,
                Event::ProviderToolError(e) if e.call_id.as_str() == "outer"
                && e.message.contains("exec media omitted: authorization")
                && e.details.as_ref().and_then(|details| details.as_text())
                    .is_some_and(|text| text.matches("completed").count() == 1)
            )));
        } else {
            assert!(events.iter().any(|e| matches!(e,
                Event::ProviderToolResult(r) if r.call_id.as_str() == "outer"
                && r.result.as_text() == Some("caught\ncompleted")
                && r.provider_content.is_empty()
            )));
        }
        h.shutdown().expect("shutdown");
    }
}

#[test]
fn duplicate_report_ahead_of_queued_success_cannot_restart_verification() {
    let temp = TempDir::new().expect("state");
    let (mut h, prompt) = fixture(temp.path(), true, true);
    let terminals = observe(&mut h);
    batch(&mut h, &prompt, &[("outer", "main", "image('key')")]);
    callback(&mut h);
    let child = nested_calls(&h, "outer", "read_image")
        .pop()
        .expect("child");
    let pause = ImagePause::install_on(&mut h, ImageVerificationCut::Validated);
    let result = prepared_result(&h, child.clone(), true, dedup::encoded_test_png());
    send_report(&mut h, result.clone());
    pause.wait();
    // Park the duplicate report itself so verification queues the canonical
    // success behind it. Hold success too, to inspect admission before cleanup.
    intercept(
        &mut h,
        vec![
            EventName::TOOL_RESULT_REPORTED,
            EventName::PROVIDER_TOOL_RESULT,
        ],
    );
    send_report(&mut h, result);
    assert!(h.runtime_io.publication.pending_intercept.is_some());
    pause.release();
    drain_verification(&mut h);
    pass(&mut h);
    assert!(
        matches!(&h.runtime_io.publication.pending_intercept.as_ref().expect("queued success").event,
        Event::ProviderToolResult(r) if r.call_id == child)
    );
    assert!(!h.tool_routing.tool_runtime.images.contains(&child));
    pass(&mut h);
    drive(&mut h, 1);
    pass(&mut h);
    assert_eq!(terminals(&child), [EventName::PROVIDER_TOOL_RESULT]);
    assert!(loaded_agent_events(&h, "s1").iter().any(|e| matches!(e,
        Event::ProviderToolResult(r) if r.call_id.as_str() == "outer"
                && r.provider_content.len() == 1
    )));
    h.shutdown().expect("shutdown");
}
