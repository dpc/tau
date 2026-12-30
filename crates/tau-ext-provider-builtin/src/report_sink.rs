use std::io::Write;

/// Whether a successfully submitted sample retained its text deltas.
#[derive(Clone, Copy)]
pub(crate) enum SampledReportText {
    /// All deltas were submitted unchanged.
    Retained,
    /// The report kept its other evidence but replaced the deltas.
    Suppressed,
}

/// Typed destination for one provider-to-harness protocol report.
///
/// The ordinary wire implementation preserves the existing encode-and-flush
/// boundary. The provider runtime implements the same boundary with an owned
/// message channel after checking that the typed value can be encoded. The
/// main-loop [`tau_client::ClientHandle`] still owns final frame-size admission
/// after cancellation arbitration.
pub(crate) trait ProviderReportSink {
    /// Record the sampler's first semantic observation before cadence
    /// filtering.
    fn observe_first_semantic(&mut self, _elapsed: std::time::Duration) {}

    /// Submit and flush one complete provider report.
    ///
    /// # Errors
    ///
    /// Returns an error when the report cannot be encoded, admitted, forwarded,
    /// or flushed.
    fn send_report(
        &mut self,
        message: tau_proto::HarnessInputMessage,
    ) -> tau_client::ClientResult<()>;

    /// Submit one sample and return whether its text deltas survived admission.
    fn send_sampled_report(
        &mut self,
        message: tau_proto::HarnessInputMessage,
        observation: Option<crate::output_cost_observation::SamplerObservation>,
    ) -> tau_client::ClientResult<SampledReportText> {
        let result = self.send_report(message);
        if let Some(observation) = observation {
            observation.finish(if result.is_ok() {
                "direct_written"
            } else {
                "direct_rejected"
            });
        }
        result.map(|()| SampledReportText::Retained)
    }
}

impl<W: Write> ProviderReportSink for tau_proto::PeerOutputWriter<W> {
    fn send_report(
        &mut self,
        message: tau_proto::HarnessInputMessage,
    ) -> tau_client::ClientResult<()> {
        self.write_message(&message)?;
        self.flush()?;
        Ok(())
    }
}
