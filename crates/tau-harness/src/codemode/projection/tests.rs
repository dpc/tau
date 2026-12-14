use tau_proto::ToolOutput;

use super::*;

#[test]
fn ordinary_maps_keep_all_fields_even_when_they_resemble_an_explicit_output() {
    let raw = json!({"kind":"tool_output", "body":"preview", "payload":42});
    assert_eq!(
        machine(&tau_proto::json_to_cbor(&raw), OutputMode::Ordinary),
        Some(raw)
    );
    let raw = json!({"kind":"tool_output","body":"preview","payload":42,
        "data":{"captured_output":"other","shell_capture":{"stdout":"raw"}}});
    assert_eq!(
        machine(&tau_proto::json_to_cbor(&raw), OutputMode::Shell),
        Some(raw)
    );
}

#[test]
fn split_capture_rechecks_the_combined_budget_on_selected_replacements() {
    let mut capture = tau_proto::ShellCapture {
        stdout: "\x01".repeat(RESULT_BYTES - 2),
        stderr: "π".into(),
        truncated: true,
        valid_utf8: false,
    };
    let report = ToolOutput::new()
        .body("preview")
        .stream_tail("")
        .shell_process_facts(tau_proto::ShellProcessFacts::exited(1));
    let mut value = report
        .clone()
        .shell_capture(capture.clone())
        .into_cbor()
        .expect("valid report");
    tau_proto::ToolReportView::Aggregate
        .select(&mut value)
        .expect("selection");
    let result = machine(&value, OutputMode::Shell).expect("exact fit");
    assert_eq!(result["stdout"], capture.stdout);
    assert_eq!(result["stderr"], "π");
    assert_eq!(result["truncated"], true);
    assert_eq!(result["valid_utf8"], false);
    assert!(serde_json::to_vec(&result).expect("projected JSON").len() <= TEXT_RECORD_BYTES);
    capture.stderr.push('x');
    assert!(report.shell_capture(capture.clone()).into_cbor().is_err());
    let replacement = ToolOutput::new()
        .body("")
        .shell_process_facts(tau_proto::ShellProcessFacts::exited(1))
        .data(tau_proto::json_to_cbor(
            &json!({"captured_output":"preview","shell_capture":capture}),
        ))
        .into_cbor()
        .expect("preselected data");
    assert!(machine(&replacement, OutputMode::Shell).is_none());
}

#[test]
fn selected_value_alone_pays_for_the_result() {
    for len in [RESULT_BYTES - 1, RESULT_BYTES, RESULT_BYTES + 1] {
        let output = ToolOutput::new()
            .body("ignored".repeat(160_000))
            .data(CborValue::Text("\x01".repeat(len)))
            .into_cbor()
            .expect("valid output");
        let selected = machine(&output, OutputMode::Ordinary);
        assert_eq!(
            selected.as_ref().and_then(Value::as_str).map(str::len),
            (len <= RESULT_BYTES).then_some(len)
        );

        // The object pays for JSON syntax and escaping, unlike a bare string.
        let object = CborValue::Map(vec![(
            "k".into(),
            CborValue::Text("\n".repeat(100) + &"x".repeat(len - 208)),
        )]);
        assert_eq!(serde_json::to_vec(&object).expect("JSON").len(), len);
        assert_eq!(
            machine(&object, OutputMode::Ordinary).is_some(),
            len <= RESULT_BYTES
        );
    }
}

#[test]
fn patch_keeps_receipt_when_the_diagnostic_would_overflow() {
    let output = ToolOutput::new()
        .body("x".repeat(RESULT_BYTES))
        .data(tau_proto::json_to_cbor(
            &json!({"partial_changes":[{"path":"created"}]}),
        ))
        .into_cbor()
        .expect("valid output");
    let receipt = machine(&output, OutputMode::Patch).expect("valid output");
    assert_eq!(receipt["partial_changes"][0]["path"], "created");
    assert!(
        receipt["body"]
            .as_str()
            .expect("notice")
            .contains("omitted")
    );
}
