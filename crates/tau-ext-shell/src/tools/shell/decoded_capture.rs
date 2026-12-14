use super::OutputStream;

/// Shared limit for the two decoded strings, measured in UTF-8 bytes.
pub(super) const MAX_DECODED_CAPTURE_BYTES: usize = tau_proto::MAX_EXEC_CAPTURE_BYTES;

/// Split strings that together retain one prefix of the decoder's emission
/// order.
#[derive(Default)]
pub(super) struct DecodedCapture {
    /// Retained stdout, without rendering labels or inserted separators.
    pub(super) stdout: String,
    /// Retained stderr, without rendering labels or inserted separators.
    pub(super) stderr: String,
    /// A character did not fit; neither pipe may append after that point.
    pub(super) truncated: bool,
}

impl DecodedCapture {
    /// Retain the decoded span, stopping at the first character that will not
    /// fit.
    pub(super) fn push(&mut self, stream: OutputStream, span: &str) {
        if self.truncated {
            return;
        }
        let remaining = MAX_DECODED_CAPTURE_BYTES - self.stdout.len() - self.stderr.len();
        let retained = span.floor_char_boundary(remaining);
        self.truncated = retained < span.len();
        let output = match stream {
            OutputStream::Stdout => &mut self.stdout,
            OutputStream::Stderr => &mut self.stderr,
        };
        output.push_str(&span[..retained]);
    }
}
