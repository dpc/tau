//! Immutable inputs for one standalone compact request and its local fallback.

/// Keep summary presentation tied to the accepted request rather than a retry.
#[derive(Clone, Copy)]
pub struct CompactPrompt<'a> {
    /// Ordinary provider prefix borrowed by native and local compact paths.
    pub request: &'a crate::Prompt<'a>,
    /// Original transaction admission clock; zero denotes unknown history.
    pub summary_time: tau_proto::UnixMicros,
}
