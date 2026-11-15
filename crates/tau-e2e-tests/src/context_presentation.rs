//! Narrow presentation matching for closed deterministic fixtures.

use std::borrow::Cow;

/// Ignore only the registered leading outer timestamp. Never traverse payload
/// text, decode escaping, or infer runtime authority from a lexical match.
pub fn without_envelope_time(text: &str) -> Cow<'_, str> {
    for family in tau_proto::registered_payload_envelopes() {
        let untimed = family.without_time(text);
        if matches!(untimed, Cow::Owned(_)) {
            return untimed;
        }
    }
    Cow::Borrowed(text)
}
