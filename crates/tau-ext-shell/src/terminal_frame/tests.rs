use std::sync::{Arc, mpsc};

use tau_proto::{
    CborValue, DiffHunk, DiffLine, DiffSummary, Event, FileDiffSummary, ImageContent, ImageDetail,
    ImageMediaType, ToolCallId, ToolError, ToolName, ToolResult, ToolResultContentPart,
    ToolResultKind, ToolType, ToolUsePayload, ToolUseState, ToolUseStatus,
};

use super::{IMAGE_TOO_LARGE_MESSAGE, budget_terminal_report, frame_fits};
use crate::Output;
use crate::display::ErrorExplanation;

/// Return the reported event from the measured terminal envelope.
fn budgeted_event(event: Event) -> Event {
    let message = budget_terminal_report(event).expect("budget terminal");
    let tau_proto::HarnessInputMessage::Emit(emit) = message else {
        panic!("expected terminal emit");
    };
    *emit.event
}

/// Return the authoritative explicit marker used for a truncated diff.
fn diff_marker() -> String {
    format!(
        "[diff truncated: complete terminal frame would exceed {} bytes]",
        tau_client::MAX_OUTBOUND_FRAME_BYTES
    )
}

/// Builds a representative successful reported terminal around caller-selected
/// provider and display content.
fn result_event(
    result: CborValue,
    provider_content: Vec<ToolResultContentPart>,
    display: ToolUseState,
) -> Event {
    Event::ToolResultReported(ToolResult {
        captured_output: None,
        presentation: Default::default(),
        call_id: ToolCallId::new("call"),
        tool_name: ToolName::new("edit"),
        tool_type: ToolType::Function,
        result,
        provider_content,
        kind: ToolResultKind::Final,
        display: Some(display),
        originator: Default::default(),
    })
}

/// Finds image data whose complete terminal envelope has the requested encoded
/// size; above CBOR's length-header threshold each added byte grows the frame
/// by exactly one byte.
fn image_event_with_frame_size(target: u64) -> Event {
    let mut data_len = usize::try_from(target).expect("test target fits usize");
    loop {
        let event = result_event(
            CborValue::Text("image metadata".to_owned()),
            vec![ToolResultContentPart::Image(ImageContent {
                media_type: ImageMediaType::Png,
                data: Arc::from(vec![0; data_len]),
                width: 1,
                height: 1,
                detail: ImageDetail::High,
            })],
            ToolUseState::default(),
        );
        let message = tau_proto::HarnessInputMessage::emit_with_persist(event.clone(), false);
        let measured =
            tau_client::encoded_outbound_frame_bytes(&message).expect("measure image frame");
        if measured == target {
            return event;
        }
        if measured < target {
            data_len += usize::try_from(target - measured).expect("positive adjustment");
        } else {
            data_len -= usize::try_from(measured - target).expect("negative adjustment");
        }
    }
}

/// Ensures producer admission uses the complete transient emit envelope at the
/// exact shared boundary rather than comparing only the image payload.
#[test]
fn complete_terminal_envelope_accepts_limit_and_rejects_next_byte() {
    let at_limit = image_event_with_frame_size(tau_client::MAX_OUTBOUND_FRAME_BYTES);
    assert!(frame_fits(&at_limit).expect("measure boundary frame"));

    let over_limit = image_event_with_frame_size(tau_client::MAX_OUTBOUND_FRAME_BYTES + 1);
    assert!(!frame_fits(&over_limit).expect("measure oversized frame"));
}

/// Ensures the real output adapter scopes the wire tool name before measuring
/// and accepts a complete reported envelope exactly at the shared limit.
#[test]
fn output_adapter_budgets_exact_frame_after_wire_name_scope() {
    let Event::ToolResultReported(mut result) =
        image_event_with_frame_size(tau_client::MAX_OUTBOUND_FRAME_BYTES)
    else {
        panic!("expected image result fixture");
    };
    result.tool_name = ToolName::new("replace");
    let (tx, rx) = mpsc::channel();
    let output = Output::channel(tx).scoped_tool(ToolName::new("replace"), ToolName::new("edit"));

    output
        .report_tool_terminal(Event::ToolResult(result))
        .expect("report exact-limit terminal");

    let tau_proto::HarnessInputMessage::Emit(emit) = rx.try_recv().expect("terminal message")
    else {
        panic!("expected terminal emit");
    };
    let Event::ToolResultReported(result) = *emit.event else {
        panic!("expected successful reported result");
    };
    assert_eq!(result.tool_name, ToolName::new("edit"));
    assert_eq!(result.provider_content.len(), 1);
}

/// Ensures an unreportable non-diff terminal records the preparation failure,
/// submits no frame, and leaves the mandatory-failure marker sticky after the
/// manual loop consumes the original error.
#[test]
fn oversized_non_diff_terminal_is_retained_as_mandatory_failure() {
    let oversized = "x".repeat(
        usize::try_from(tau_client::MAX_OUTBOUND_FRAME_BYTES).expect("frame limit fits usize"),
    );
    let event = Event::ToolError(ToolError {
        captured_output: None,
        presentation: Default::default(),
        call_id: ToolCallId::new("call"),
        tool_name: ToolName::new("read"),
        tool_type: ToolType::Function,
        message: oversized.clone(),
        details: None,
        display: Some(ToolUseState {
            status: ToolUseStatus::Error,
            status_text: oversized,
            ..Default::default()
        }),
        originator: Default::default(),
    });
    let (tx, rx) = mpsc::channel();
    let output = Output::channel(tx);

    let error = output
        .report_tool_terminal(event)
        .expect_err("oversized terminal must fail preparation");

    assert!(matches!(error, tau_client::ClientError::Overloaded));
    assert!(
        rx.try_recv().is_err(),
        "failed preparation must submit no frame"
    );
    assert!(output.mandatory_output_failed());
    let retained = output
        .take_mandatory_failure()
        .expect_err("manual loop must observe preparation failure");
    assert_eq!(retained.to_string(), error.to_string());
    assert!(output.mandatory_output_failed());
}

/// Ensures an image that makes its complete envelope oversized becomes a clean
/// typed tool error and never falls back to base64 or generic text content.
#[test]
fn oversized_typed_image_becomes_byte_free_local_error() {
    let event = image_event_with_frame_size(tau_client::MAX_OUTBOUND_FRAME_BYTES + 1);
    let event = budgeted_event(event);
    let Event::ToolErrorReported(error) = event else {
        panic!("expected reported tool error");
    };
    assert_eq!(error.message, "image-limit-exceeded");
    assert_eq!(error.explanation(), IMAGE_TOO_LARGE_MESSAGE);
    assert!(frame_fits(&Event::ToolErrorReported(error)).expect("measure local error"));
}

/// Builds one intentionally oversized structured diff while keeping the
/// agent-visible edit result and path evidence compact.
fn oversized_diff_payload(path: &str) -> ToolUsePayload {
    ToolUsePayload::Diffs {
        files: vec![FileDiffSummary {
            path: path.to_owned(),
            diff: oversized_diff_summary(),
        }],
    }
}

/// Builds the singular structured diff emitted by both `edit`
/// implementations.
fn oversized_diff_summary() -> DiffSummary {
    DiffSummary {
        added: 1,
        removed: 0,
        hunks: vec![DiffHunk {
            old_start: 1,
            old_count: 0,
            new_start: 1,
            new_count: 1,
            lines: vec![DiffLine::Add {
                text: "x".repeat(
                    usize::try_from(tau_client::MAX_OUTBOUND_FRAME_BYTES)
                        .expect("frame limit fits usize"),
                ),
            }],
        }],
    }
}

/// Ensures both edit implementations retain their minimal result and all
/// non-payload display facts when a singular optional diff is oversized.
#[test]
fn oversized_singular_edit_diff_retains_minimal_result_and_display_facts() {
    let result_value = CborValue::Map(vec![(
        CborValue::Text("changed".to_owned()),
        CborValue::Bool(true),
    )]);
    let event = result_event(
        result_value.clone(),
        Vec::new(),
        ToolUseState {
            args: "src/large.rs 1..<2".to_owned(),
            status: ToolUseStatus::Success,
            status_text: "ok".to_owned(),
            payload: Some(ToolUsePayload::Diff(oversized_diff_summary())),
            ..Default::default()
        },
    );

    let event = budgeted_event(event);
    let Event::ToolResultReported(result) = &event else {
        panic!("expected reported edit result");
    };
    let display = result.display.as_ref().expect("retained display");
    assert_eq!(result.result, result_value);
    assert_eq!(display.args, "src/large.rs 1..<2");
    assert_eq!(display.status, ToolUseStatus::Success);
    assert_eq!(display.status_text, "ok");
    assert_eq!(
        display.payload,
        Some(ToolUsePayload::Text {
            text: diff_marker(),
        })
    );
    assert!(frame_fits(&event).expect("measure truncated edit"));
}

/// Ensures a successful side effect retains truthful minimal success and
/// changed-file evidence while only its optional UI diff is truncated.
#[test]
fn oversized_success_diff_retains_result_and_changed_path_evidence() {
    let summary = CborValue::Map(vec![
        (
            CborValue::Text("format".to_owned()),
            CborValue::Text("status path...".to_owned()),
        ),
        (
            CborValue::Text("output".to_owned()),
            CborValue::Text("M src/large.rs".to_owned()),
        ),
    ]);
    let event = result_event(
        summary.clone(),
        Vec::new(),
        ToolUseState {
            args: "src/large.rs".to_owned(),
            info_chips: vec!["1F".to_owned()],
            status: ToolUseStatus::Success,
            status_text: "ok".to_owned(),
            payload: Some(oversized_diff_payload("src/large.rs")),
            ..Default::default()
        },
    );

    let event = budgeted_event(event);
    let Event::ToolResultReported(result) = &event else {
        panic!("expected reported tool result");
    };
    let display = result.display.as_ref().expect("retained display");
    assert_eq!(result.result, summary);
    assert_eq!(display.args, "src/large.rs");
    assert_eq!(display.info_chips, ["1F"]);
    assert_eq!(display.status, ToolUseStatus::Success);
    assert_eq!(display.status_text, "ok");
    assert_eq!(
        display.payload.as_ref(),
        Some(&ToolUsePayload::Text {
            text: format!("{}\nChanged files:\nsrc/large.rs", diff_marker()),
        })
    );
    assert!(frame_fits(&event).expect("measure truncated success"));
}

/// Ensures a partially applied edit failure retains its structured changed-file
/// evidence while dropping only the oversized optional UI diff.
#[test]
fn oversized_failure_diff_retains_partial_change_details() {
    let details = CborValue::Map(vec![(
        CborValue::Text("changed_files".to_owned()),
        CborValue::Array(vec![CborValue::Text("src/applied.rs".to_owned())]),
    )]);
    let event = Event::ToolErrorReported(ToolError {
        captured_output: None,
        presentation: Default::default(),
        call_id: ToolCallId::new("call"),
        tool_name: ToolName::new("apply_patch"),
        tool_type: ToolType::Function,
        message: "later hunk failed".to_owned(),
        details: Some(details.clone()),
        display: Some(ToolUseState {
            args: "src/applied.rs".to_owned(),
            info_chips: vec!["1F".to_owned()],
            status: ToolUseStatus::Error,
            status_text: "later hunk failed".to_owned(),
            payload: Some(oversized_diff_payload("src/applied.rs")),
            ..Default::default()
        }),
        originator: Default::default(),
    });

    let event = budgeted_event(event);
    let Event::ToolErrorReported(error) = &event else {
        panic!("expected reported tool error");
    };
    let display = error.display.as_ref().expect("retained display");
    assert_eq!(error.details.as_ref(), Some(&details));
    assert_eq!(display.args, "src/applied.rs");
    assert_eq!(display.info_chips, ["1F"]);
    assert_eq!(display.status, ToolUseStatus::Error);
    assert_eq!(display.status_text, "later hunk failed");
    assert_eq!(
        display.payload.as_ref(),
        Some(&ToolUsePayload::Text {
            text: format!("{}\nChanged files:\nsrc/applied.rs", diff_marker()),
        })
    );
    assert!(frame_fits(&event).expect("measure truncated failure"));
}

/// Ensures duplicated path labels in an optional multi-file diff cannot keep an
/// otherwise reportable truthful result above the frame cap after truncation.
#[test]
fn oversized_path_label_marker_compacts_and_final_frame_fits() {
    let paths = (0..2_000)
        .map(|index| format!("src/{index:04}-{}.rs", "p".repeat(2_980)))
        .collect::<Vec<_>>();
    let summary = paths.join("\n");
    let files = paths
        .iter()
        .map(|path| FileDiffSummary {
            path: path.clone(),
            diff: DiffSummary::default(),
        })
        .collect();
    let event = result_event(
        CborValue::Text(summary.clone()),
        Vec::new(),
        ToolUseState {
            args: format!("{},…", paths[0]),
            info_chips: vec![format!("{}F", paths.len())],
            status: ToolUseStatus::Success,
            status_text: "ok".to_owned(),
            payload: Some(ToolUsePayload::Diffs { files }),
            ..Default::default()
        },
    );

    let event = budgeted_event(event);
    let Event::ToolResultReported(result) = &event else {
        panic!("expected reported tool result");
    };
    assert_eq!(result.result, CborValue::Text(summary));
    assert_eq!(
        result
            .display
            .as_ref()
            .and_then(|display| display.payload.as_ref()),
        Some(&ToolUsePayload::Text {
            text: "[diff truncated]".to_owned(),
        })
    );
    assert!(frame_fits(&event).expect("measure compacted path marker"));
}

/// Checks the last two fallbacks at the exact cap for edit success and a
/// partially applied patch failure, without sacrificing any report facts.
#[test]
fn diff_fallback_preserves_exact_cap_report() {
    use tau_proto::HarnessInputMessage;

    let cap = tau_client::MAX_OUTBOUND_FRAME_BYTES;
    for partial_patch in [false, true] {
        let report = |padding: usize, payload| {
            let details = CborValue::Map(vec![(
                CborValue::Text("output".to_owned()),
                CborValue::Text(format!("M src/applied.rs\n{}", "x".repeat(padding))),
            )]);
            let display = ToolUseState {
                args: "src/applied.rs".to_owned(),
                info_chips: vec!["1F".to_owned()],
                status: if partial_patch {
                    ToolUseStatus::Error
                } else {
                    ToolUseStatus::Success
                },
                status_text: if partial_patch {
                    "later hunk failed"
                } else {
                    "ok"
                }
                .to_owned(),
                payload,
                ..Default::default()
            };
            if partial_patch {
                Event::ToolErrorReported(ToolError {
                    captured_output: None,
                    presentation: Default::default(),
                    call_id: ToolCallId::new("call"),
                    tool_name: ToolName::new("apply_patch"),
                    tool_type: ToolType::Function,
                    message: "later hunk failed".to_owned(),
                    details: Some(details),
                    display: Some(display),
                    originator: Default::default(),
                })
            } else {
                result_event(details, Vec::new(), display)
            }
        };
        let diff = || {
            Some(if partial_patch {
                oversized_diff_payload("src/applied.rs")
            } else {
                ToolUsePayload::Diff(oversized_diff_summary())
            })
        };
        let compact = || {
            Some(ToolUsePayload::Text {
                text: "[diff truncated]".to_owned(),
            })
        };
        let measure = |event| {
            let message = HarnessInputMessage::emit_with_persist(event, false);
            tau_client::encoded_outbound_frame_bytes(&message).expect("measure terminal frame")
        };
        // Use a starting size on the same side of the CBOR text header
        // threshold as the final size, so each additional byte counts once.
        let probe = usize::try_from(cap).expect("frame limit fits usize");
        for marker in [compact(), None] {
            let excess = measure(report(probe, marker.clone())) - cap;
            let padding = probe - usize::try_from(excess).expect("frame overhead fits usize");
            let expected = report(padding, marker.clone());
            assert_eq!(measure(expected.clone()), cap);
            assert_eq!(budgeted_event(report(padding, diff())), expected);
            if partial_patch && marker.is_none() {
                assert!(matches!(
                    budget_terminal_report(report(padding + 1, diff())),
                    Err(tau_client::ClientError::Overloaded)
                ));
            }
        }
    }
}
