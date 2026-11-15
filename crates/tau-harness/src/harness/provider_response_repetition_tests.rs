use ciborium::Value as CborValue;

use super::repetitive_tool_arguments;

/// Bounded JSON inspection keeps an earlier hit even when the sample ends
/// inside a Unicode scalar, and never confuses sample truncation with
/// execution.
#[test]
fn tool_advisory_json_prefix_keeps_unicode_hits_at_a_split_scalar() {
    // The opening array and string quote leave 16,382 bytes for four-byte
    // scalars, forcing the fixed 16 KiB sample to end in a partial scalar.
    let arguments = CborValue::Array(vec![CborValue::Text("🦀".repeat(20_000))]);
    assert!(repetitive_tool_arguments(&arguments));
}

/// A large completed argument with repetition only beyond the bounded sample
/// intentionally receives no advisory; the actual tool input remains untouched.
#[test]
fn tool_advisory_json_prefix_omits_late_only_repetition() {
    let prefix = (0..2048)
        .map(|index| format!("entry-{index:08x};"))
        .collect::<String>();
    let arguments = CborValue::Array(vec![CborValue::Text(format!(
        "{prefix}{}",
        "🦀".repeat(1024)
    ))]);
    assert!(!repetitive_tool_arguments(&arguments));
}
