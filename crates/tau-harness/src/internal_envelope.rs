//! Exact-close framing for harness-authored internal model input.

use std::borrow::Cow;

/// Frame one harness-authored internal payload for model-visible context.
///
/// The typed event or pending prompt that calls this function, rather than text
/// matching, establishes the envelope's provenance.
pub(crate) fn frame(body: &str) -> String {
    tau_proto::TAU_INTERNAL_PAYLOAD_ENVELOPE.render(body)
}

/// Neutralize the sole exact close token that could terminate a trusted
/// envelope. Apply this to every untrusted provider-visible payload.
pub(crate) fn escape_untrusted_close(body: &str) -> Cow<'_, str> {
    let mut escaped = tau_proto::TAU_INTERNAL_PAYLOAD_ENVELOPE.escape_body(body);
    for family in tau_proto::SEMANTIC_PAYLOAD_ENVELOPES {
        if escaped.contains(family.exact_close) {
            escaped = Cow::Owned(escaped.replace(family.exact_close, family.visible_close));
        }
    }
    escaped
}

/// Return the body of one exact internal envelope.
///
/// Callers use this only after typed harness provenance has selected an
/// internal prompt; payload text alone never establishes provenance.
#[cfg(test)]
pub(crate) fn body(text: &str) -> Option<&str> {
    for family in std::iter::once(tau_proto::TAU_INTERNAL_PAYLOAD_ENVELOPE)
        .chain(tau_proto::SEMANTIC_PAYLOAD_ENVELOPES)
    {
        if family.matches_whole(text) {
            return text
                .split_once('>')?
                .1
                .strip_suffix(family.exact_close)
                .map(display_body);
        }
    }
    None
}

/// Read one displayed body for the echo fixture, accepting older compact
/// frames too. Display text cannot distinguish a producer's final LF.
#[cfg(any(test, feature = "echo-agent"))]
pub(crate) fn display_body(body: &str) -> &str {
    body.strip_prefix('\n')
        .and_then(|text| text.strip_suffix('\n'))
        .unwrap_or(body)
}
