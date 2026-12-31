use std::time::Duration;

use super::*;
use crate::{
    ByteCount, OutputOmission, ProviderToolResultStatus, SavedOutput, ShellProcessOutcome,
    ShellProcessOutcomeSource, ShellTerminationReason, measure_provider_tool_result_text,
    write_provider_tool_result_text,
};

#[test]
fn split_shell_capture_is_report_only_and_requires_one_valid_process_aggregate() {
    let capture = ShellCapture {
        stdout: "out\n".into(),
        stderr: "err".into(),
        truncated: false,
        valid_utf8: true,
    };
    let report = ToolOutput::new()
        .body("out out\nerr err")
        .stream_tail("err err")
        .shell_capture(capture.clone());
    assert!(report.clone().into_cbor().is_err());
    let facts = ShellProcessFacts::exited(2);
    let report = report.shell_process_facts(facts);
    assert!(report.clone().data(true.into()).into_cbor().is_err());
    let mut direct = report.into_cbor().expect("valid capture");
    let mut nested = direct.clone();
    ToolReportView::Differential
        .select(&mut direct)
        .expect("direct");
    assert_eq!(
        direct,
        ToolOutput::new()
            .body("err err")
            .shell_process_facts(facts)
            .into_cbor()
            .expect("direct output")
    );
    ToolReportView::Aggregate
        .select(&mut nested)
        .expect("nested");
    assert!(!ToolOutput::has_report_capture(&nested));
    let data = crate::cbor_field(&nested, "data").expect("selected data");
    assert_eq!(
        crate::cbor_field(data, "captured_output"),
        Some(&"out out\nerr err".into())
    );
    let selected: ShellCapture = crate::cbor_field(data, "shell_capture")
        .expect("split capture")
        .deserialized()
        .expect("typed split streams");
    assert_eq!(selected, capture);
}

/// One producer payload must support both destinations, including prior
/// harnesses that require the sender to select before writing the report.
#[test]
fn dual_report_preserves_differential_and_legacy_aggregate() {
    let report = ToolOutput::new()
        .body("first\nlast")
        .stream_tail("last")
        .shell_process_facts(ShellProcessFacts::exited(7))
        .into_cbor()
        .expect("dual result");
    let mut direct = report.clone();
    ToolReportView::Differential
        .select(&mut direct)
        .expect("direct");
    assert_eq!(
        direct,
        ToolOutput::new()
            .body("last")
            .shell_process_facts(ShellProcessFacts::exited(7))
            .into_cbor()
            .expect("direct wire fixture")
    );
    let mut nested = report.clone();
    ToolReportView::Aggregate
        .select(&mut nested)
        .expect("nested");
    assert_eq!(
        nested,
        ToolOutput::new()
            .body("last")
            .shell_process_facts(ShellProcessFacts::exited(7))
            .data(CborValue::Map(vec![(
                "captured_output".into(),
                "first\nlast".into()
            )]))
            .into_cbor()
            .expect("nested wire fixture")
    );
    let mut malformed = report;
    let CborValue::Map(fields) = &mut malformed else {
        unreachable!()
    };
    fields.push(("aggregate_body".into(), CborValue::Null));
    assert!(ToolReportView::Aggregate.select(&mut malformed).is_err());
}

/// Explicit body and header placement must not depend on key names or newlines;
/// every renderer and its byte measurement must agree and keep machine data
/// hidden.
#[test]
fn explicit_presentation_survives_all_canonical_renderers() {
    let value = ToolOutput::new()
        .format("records")
        .duration(Duration::from_millis(12))
        .custom_header("notes", "a\nb")
        .custom_header("count", "1")
        .custom_header("count", "2")
        .body("tail\u{1b}\nnext\r")
        .data(CborValue::Text("secret machine data".repeat(100_000)))
        .into_cbor()
        .expect("valid explicit output");
    let response = ToolResponse::from_cbor(&value);
    assert_eq!(response.raw, value);
    let expected = "format: records\nduration: 12ms\nnotes: a\\nb\ncount: 2\n\ntail\\x1b\nnext\\r";
    assert_eq!(response.render(), expected);
    for (status, prefix) in [
        (ProviderToolResultStatus::Success, ""),
        (
            ProviderToolResultStatus::Error { message: "failed" },
            "error: failed\n",
        ),
    ] {
        let mut rendered = String::new();
        write_provider_tool_result_text(&value, status, &mut rendered)
            .expect("write canonical text");
        assert_eq!(rendered, format!("{prefix}{expected}"));
        assert_eq!(
            measure_provider_tool_result_text(&value, status).rendered_bytes,
            rendered.len(),
        );
    }
}

/// Semantic blocks replace themselves, remain separate from data, and preserve
/// process source authority even when the command's exit code is nonzero.
#[test]
fn facts_roundtrip_and_replacement_do_not_classify_the_tool() {
    let retention = OutputRetention {
        omission: Some(OutputOmission {
            rendered_bytes_omitted: Some(ByteCount::new(123)),
        }),
        saved: Some(SavedArtifact::Available(SavedOutput {
            path: "/tmp/rendered".into(),
            retained_rendered_bytes: ByteCount::new(456),
            complete_rendering: false,
        })),
    };
    let data = CborValue::Map(vec![
        ("termination_reason".into(), "exit".into()),
        ("exit_code".into(), CborValue::Integer(0.into())),
    ]);
    let value = ToolOutput::new()
        .shell_process_facts(ShellProcessFacts::exited(0))
        .shell_process_facts(ShellProcessFacts::exited(2))
        .output_retention(OutputRetention::default())
        .output_retention(retention.clone())
        .data(data.clone())
        .into_cbor()
        .expect("valid composed facts");
    let decoded = ToolOutput::from_cbor(&value).expect("decode composed facts");
    assert_eq!(decoded.machine_data(), Some(&data));
    assert_eq!(decoded.retention(), Some(&retention));
    assert_eq!(
        decoded
            .headers()
            .iter()
            .filter(|header| header.key == "exit_code")
            .count(),
        1
    );
    for source in [
        ShellProcessOutcomeSource::ToolResult,
        ShellProcessOutcomeSource::ToolErrorDetails,
    ] {
        let outcome =
            ShellProcessOutcome::from_cbor(source, &value).expect("canonical process facts");
        assert_eq!(outcome.source(), source);
        assert_eq!(outcome.exit_code(), Some(2));
        assert!(!outcome.success());
    }
    let start_error = ToolOutput::new()
        .shell_process_facts(ShellProcessFacts::start_error())
        .into_cbor()
        .expect("valid start failure facts");
    assert!(ShellProcessOutcome::from_result(&start_error).is_none());
    assert!(ShellProcessOutcome::from_error_details(&start_error).is_some());
}

/// Saving nothing, failing a save, and retaining a complete rendering are
/// distinct facts, including when no displayed text was omitted.
#[test]
fn retention_states_and_conflicting_custom_headers_are_explicit() {
    for saved in [
        None,
        Some(SavedArtifact::Unavailable),
        Some(SavedArtifact::Available(SavedOutput {
            path: "/tmp/whole".into(),
            retained_rendered_bytes: ByteCount::new(7),
            complete_rendering: true,
        })),
    ] {
        let retention = OutputRetention {
            omission: None,
            saved,
        };
        let value = ToolOutput::new()
            .output_retention(retention.clone())
            .into_cbor()
            .expect("valid retention state");
        assert_eq!(
            ToolOutput::from_cbor(&value)
                .expect("decode retention")
                .retention(),
            Some(&retention)
        );
        assert!(
            !ToolResponse::from_cbor(&value)
                .render()
                .contains("truncated")
        );
    }
    for name in ["format", "exit_code", "truncated", "saved_output_path"] {
        assert!(
            ToolOutput::new()
                .custom_header(name, "conflict")
                .into_cbor()
                .is_err()
        );
    }
}

/// Cancellation and timeout retain observed signal evidence without becoming
/// a normal successful exit; impossible normal-exit observations are rejected.
#[test]
fn operational_reasons_are_closed_and_coherent() {
    for facts in [
        ShellProcessFacts::canceled(None, Some(9)).expect("cancellation observation"),
        ShellProcessFacts::timed_out(None, Some(9)).expect("timeout observation"),
        ShellProcessFacts::signaled(15).expect("signal observation"),
    ] {
        let value = ToolOutput::new()
            .shell_process_facts(facts)
            .into_cbor()
            .expect("valid observed facts");
        let parsed = ShellProcessOutcome::from_result(&value).expect("canonical process facts");
        assert_eq!(parsed.termination_reason(), facts.reason());
        assert_eq!(parsed.signal(), facts.signal());
        assert!(!parsed.success());
    }
    assert!(ShellProcessFacts::new(ShellTerminationReason::Exit, Some(0), Some(9)).is_err());
    assert!(ShellProcessFacts::signaled(0).is_err());
    assert!(ShellProcessFacts::new(ShellTerminationReason::StartError, Some(2), None).is_err());
}

/// Malformed explicit headers must fail before any output is emitted, so the
/// materialized, streamed and measured canonical projections cannot diverge.
#[test]
fn malformed_headers_have_one_canonical_diagnostic() {
    let mut value = ToolOutput::new()
        .custom_header("count", "1")
        .body("hidden")
        .into_cbor()
        .expect("valid output before mutation");
    let CborValue::Map(fields) = &mut value else {
        panic!("explicit record")
    };
    let headers = fields
        .iter_mut()
        .find_map(|(name, value)| {
            matches!(name, CborValue::Text(name) if name == "headers").then_some(value)
        })
        .expect("headers");
    let CborValue::Array(headers) = headers else {
        panic!("header array")
    };
    headers.push(CborValue::Null);
    assert!(ToolOutput::from_cbor(&value).is_err());
    let expected = "error: invalid-tool-output";
    assert_eq!(ToolResponse::from_cbor(&value).render(), expected);
    let mut rendered = String::new();
    write_provider_tool_result_text(&value, ProviderToolResultStatus::Success, &mut rendered)
        .expect("write diagnostic");
    assert_eq!(rendered, expected);
    assert_eq!(
        measure_provider_tool_result_text(&value, ProviderToolResultStatus::Success).rendered_bytes,
        expected.len()
    );
}

#[test]
fn custom_exit_header_does_not_mask_process_status() {
    let value = ToolOutput::new()
        .custom_header("exit", "north")
        .shell_process_facts(ShellProcessFacts::exited(2))
        .body("failure")
        .into_cbor()
        .expect("valid result");
    let text = ToolResponse::from_cbor(&value).render();
    assert_eq!(
        text,
        "exit: north\ntermination_reason: exit\nexit_code: 2\n\nfailure"
    );
    let status = ProviderToolResultStatus::Success;
    assert_eq!(
        measure_provider_tool_result_text(&value, status).rendered_bytes,
        text.len()
    );
}
