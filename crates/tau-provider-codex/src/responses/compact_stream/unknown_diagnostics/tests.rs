use std::io::{self, Write};
use std::sync::{Arc, Mutex};

use super::super::{CompactItemPhase, CompactStreamShape};
use super::*;

/// In-memory normal-log capture for privacy and flood-bound assertions.
#[derive(Clone, Default)]
struct TraceWriter {
    /// Captured formatted records shared by subscriber clones.
    bytes: Arc<Mutex<Vec<u8>>>,
}

impl Write for TraceWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.bytes
            .lock()
            .expect("trace lock")
            .extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Captures the normal compatibility logs emitted by one validation scenario.
fn capture_trace(run: impl FnOnce()) -> String {
    let writer = TraceWriter::default();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_max_level(tracing::Level::INFO)
        .with_writer({
            let writer = writer.clone();
            move || writer.clone()
        })
        .finish();
    tracing::subscriber::with_default(subscriber, run);
    let bytes = writer.bytes.lock().expect("trace lock").clone();
    String::from_utf8(bytes).expect("UTF-8 logs")
}

/// Presence is discoverable at normal levels, duplicate and distinct floods are
/// bounded, and malformed provider labels never leak into ordinary logs.
#[test]
fn unknown_diagnostics_are_searchable_bounded_and_sanitized() {
    let mut diagnostics = UnknownDiagnostics::default();
    let text = capture_trace(|| {
        for _ in 0..100 {
            diagnostics.observe(
                "ap-test",
                CompactItemPhase::Added,
                "event_type",
                Some("response.notification.future"),
                "ignored_informational",
            );
        }
        diagnostics.observe(
            "ap-test",
            CompactItemPhase::Added,
            "output_item_type",
            Some("private\nsecret"),
            "rejected_output_item",
        );
        diagnostics.observe(
            "ap-test",
            CompactItemPhase::Added,
            "event_type",
            Some("response.unknown"),
            "rejected_unknown_shape",
        );
        for n in 0..100 {
            diagnostics.observe(
                "ap-test",
                CompactItemPhase::Added,
                "event_type",
                Some(&format!("response.notification.future{n}")),
                "ignored_informational",
            );
        }
    });
    assert!(text.contains("ignored_informational"));
    assert!(text.contains("rejected_unknown_shape"));
    assert!(text.contains("output_item_type"));
    assert!(text.contains("rejected_output_item"));
    assert!(text.contains("phase=Added"));
    assert!(text.contains("ap-test"));
    assert!(!text.contains("private\nsecret"));
    assert!(text.contains("<invalid-type>"));
    assert_eq!(text.lines().count(), MAX_KINDS + 1);
    assert_eq!(text.matches("unknown_kind_limit").count(), 1);
    assert_eq!(diagnostics.seen.len(), MAX_KINDS);
    assert!(diagnostics.suppressed >= 100);
    assert_eq!(safe_label(Some(&"a".repeat(97))), "<invalid-type>");
    assert_eq!(safe_label(Some("☃")), "<invalid-type>");
}

/// Recognized telemetry does not consume diagnostic slots, but new fields
/// on those same envelopes still do.
#[test]
fn compact_telemetry_reports_only_unknown_fields() {
    let mut shape = CompactStreamShape::default();
    let timing = serde_json::json!({
        "type": "responsesapi.websocket_timing",
        "timing_metrics": {"total_turn_time_s": 1.25}
    });
    let mut quota = serde_json::json!({
        "type": "codex.rate_limits",
        "plan_type": "plus",
        "rate_limits": {"secondary": {"used_percent": 45}},
        "code_review_rate_limits": null,
        "credits": {"has_credits": true}
    });
    let known = capture_trace(|| {
        for event in [&timing, &quota] {
            shape
                .validate_observed(event, "ap-test")
                .expect("telemetry");
        }
        quota["metered_limit_name"] = "codex".into();
        quota["limit_name"] = "codex".into();
        shape
            .validate_observed(&quota, "ap-test")
            .expect("named quota");
    });
    assert!(known.is_empty(), "{known}");

    quota["future_quota_field"] = "provider-private-payload".into();
    let novel = capture_trace(|| {
        shape
            .validate_observed(&quota, "ap-test")
            .expect("additive quota");
    });
    assert_eq!(novel.lines().count(), 1, "{novel}");
    assert!(novel.contains("event_field"), "{novel}");
    assert!(novel.contains("future_quota_field"), "{novel}");
    assert!(!novel.contains("provider-private-payload"), "{novel}");
}

/// Known incompatible content parts are rejected and named without their
/// payload.
#[test]
fn compact_content_part_diagnostics_distinguish_ignored_and_rejected() {
    let mut shape = CompactStreamShape::default();
    for (kind, rejected, disposition) in [
        ("future_part", false, "ignored_informational"),
        ("refusal", true, "rejected_content_part"),
    ] {
        let event = serde_json::json!({
            "type": "response.content_part.done",
            "part": {"type": kind, "text": "provider-private-payload"}
        });
        let text = capture_trace(|| {
            assert_eq!(
                shape.validate_observed(&event, "ap-test").is_err(),
                rejected
            );
        });
        let part = text
            .lines()
            .find(|line| line.contains("content_part_type"))
            .expect("content part diagnostic");
        assert!(part.contains(kind), "{part}");
        assert!(part.contains(disposition), "{part}");
        assert!(!text.contains("provider-private-payload"), "{text}");
    }
}
