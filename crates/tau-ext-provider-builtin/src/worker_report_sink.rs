//! Provider worker report measurement and queue admission.

use super::*;
use crate::report_sink::SampledReportText;

/// Direct typed report destination for one finite prompt attempt.
pub(super) struct WorkerReportSink<W = ManualRuntimeWaker> {
    /// First semantic observation for this finite attempt, independent of
    /// updates.
    pub(super) dispatch_to_first_semantic_us: Option<u64>,
    /// Channel carrying admitted reports to the provider main loop.
    pub(super) tx: Sender<WorkerMessage>,
    /// Wake handle signaled after the report is queued.
    pub(super) waker: W,
    /// Shared typed-output queue depth for private observations.
    pub(super) worker_output_depth: Option<Arc<WorkerQueueState>>,
    /// Global-cancel generation captured synchronously at dispatch.
    pub(super) cancel_generation: u64,
    /// Prompt identity used for targeted-cancel commit validation.
    pub(super) agent_prompt_id: tau_proto::AgentPromptId,
    /// Harness-authoritative ordinal applied before typed report measurement.
    pub(super) attempt: tau_proto::ProviderAttempt,
}

/// Wake capability used after a typed worker report becomes channel-visible.
pub(super) trait WorkerReportWaker {
    /// Wake the provider main loop.
    fn wake_provider_loop(&self);
}

impl WorkerReportWaker for ManualRuntimeWaker {
    fn wake_provider_loop(&self) {
        self.wake();
    }
}

impl<W: WorkerReportWaker> ProviderReportSink for WorkerReportSink<W> {
    fn observe_first_semantic(&mut self, elapsed: Duration) {
        self.dispatch_to_first_semantic_us
            .get_or_insert(u64::try_from(elapsed.as_micros()).unwrap_or(u64::MAX));
    }

    fn send_report(&mut self, message: HarnessInputMessage) -> ClientResult<()> {
        self.send_report_inner(message, None, tau_proto::MAX_SEMANTIC_MESSAGE_BYTES)
            .map(|_| ())
    }

    fn send_sampled_report(
        &mut self,
        message: HarnessInputMessage,
        observation: Option<SamplerObservation>,
    ) -> ClientResult<SampledReportText> {
        // Samplers need to know if text was suppressed before sampling again.
        // Use the final frame limit here so the main loop cannot trim it later.
        self.send_report_inner(message, observation, tau_client::MAX_OUTBOUND_FRAME_BYTES)
    }
}

impl<W: WorkerReportWaker> WorkerReportSink<W> {
    /// Attach finite-attempt authority, then measure, admit, and wake the
    /// report.
    fn send_report_inner(
        &mut self,
        mut message: HarnessInputMessage,
        sampler: Option<SamplerObservation>,
        limit: u64,
    ) -> ClientResult<SampledReportText> {
        if let HarnessInputMessage::Emit(emit) = &mut message
            && let Event::ProviderResponseFinishedReported(finished) = emit.event.as_mut()
            && finished.agent_prompt_id == self.agent_prompt_id
        {
            finished.provider_attempt = self.attempt;
            finished.dispatch_to_first_semantic_us = self.dispatch_to_first_semantic_us;
        }
        let observation_started =
            output_cost_observation::worker_measurement_start(self.worker_output_depth.as_ref());
        let output = match tau_client::PeerOutput::prepare(message)
            .and_then(|output| bound_provider_report(output, limit))
        {
            Ok(output) => output,
            Err(error) => {
                if let Some(sampler) = sampler {
                    sampler.finish("worker_measure_rejected");
                }
                return Err(error);
            }
        };
        let text = match output.message() {
            HarnessInputMessage::Emit(emit)
                if matches!(
                    emit.event.as_ref(),
                    Event::ProviderResponseUpdatedReported(update)
                        if update.deltas == [tau_proto::ProviderResponseTextDelta::Suppressed]
                ) =>
            {
                SampledReportText::Suppressed
            }
            _ => SampledReportText::Retained,
        };
        let provider_correlation = sampler.map(|sampler| sampler.finish("worker_measure_started"));
        let frame_bytes = output.encoded_bytes();
        let send = |output_cost: Option<WorkerOutputObservation>| {
            let admission = output_cost.as_ref().map(WorkerOutputObservation::admission);
            send_observed_worker_output(
                &self.tx,
                WorkerMessage::Output {
                    output,
                    output_cost,
                    cancel_generation: self.cancel_generation,
                    agent_prompt_id: self.agent_prompt_id.clone(),
                },
                admission,
            )
        };
        let send_result = if let Some(state) = &self.worker_output_depth {
            let _admission = state
                .admission
                .lock()
                .expect("worker output admission lock");
            let output_cost = WorkerOutputObservation::pending(
                Some(state),
                provider_correlation.unwrap_or_else(output_cost_observation::next_correlation),
                observation_started,
                frame_bytes,
            );
            send(output_cost)
        } else {
            send(None)
        };
        if send_result.is_err() {
            return Err(path_std_io::Error::from(path_std_io::ErrorKind::BrokenPipe).into());
        }
        self.waker.wake_provider_loop();
        Ok(text)
    }
}

/// Send one output while closing enabled queue ownership on disconnection.
fn send_observed_worker_output(
    tx: &Sender<WorkerMessage>,
    message: WorkerMessage,
    admission: Option<output_cost_observation::WorkerQueueAdmission>,
) -> Result<(), ()> {
    match tx.send(message) {
        Ok(()) => {
            if let Some(admission) = admission {
                admission.admitted();
            }
            Ok(())
        }
        Err(error) => {
            if let Some(admission) = admission {
                admission.rejected();
            }
            if let WorkerMessage::Output {
                output_cost: Some(observation),
                ..
            } = error.0
            {
                observation.finish("queue_closed");
            }
            Err(())
        }
    }
}

/// Check the old worker encoder's validity boundary without moving the final
/// frame-size admission ahead of main-loop cancellation arbitration.
#[cfg(test)]
pub(super) fn prepare_worker_report(
    message: HarnessInputMessage,
) -> ClientResult<tau_client::PeerOutput> {
    bound_provider_report(
        tau_client::PeerOutput::prepare(message)?,
        tau_proto::MAX_SEMANTIC_MESSAGE_BYTES,
    )
}

/// Preserve ownership and finite-attempt evidence when an otherwise valid
/// provider update or terminal exceeds this handoff's encoded budget.
pub(super) fn bound_provider_report(
    output: tau_client::PeerOutput,
    limit: u64,
) -> ClientResult<tau_client::PeerOutput> {
    if output.encoded_bytes() <= limit {
        return Ok(output);
    }
    let mut message = output.into_message();
    if let HarnessInputMessage::Emit(emit) = &mut message {
        match emit.event.as_mut() {
            Event::ProviderResponseFinishedReported(report) => report.discard_oversized_output(),
            Event::ProviderResponseUpdatedReported(update) => {
                if !update.deltas.is_empty() {
                    update.deltas = vec![tau_proto::ProviderResponseTextDelta::Suppressed];
                }
                if let Some(status) = &mut update.status {
                    status.text.clear();
                    status.native_tool = None;
                    if !status.clear_response && status.retry.is_none() {
                        update.status = None;
                    }
                }
            }
            _ => {
                return Err(path_std_io::Error::new(
                    path_std_io::ErrorKind::InvalidData,
                    "oversized non-response report",
                )
                .into());
            }
        }
    }
    let replacement = tau_client::PeerOutput::prepare(message)?;
    if replacement.encoded_bytes() > limit {
        return Err(path_std_io::Error::new(
            path_std_io::ErrorKind::InvalidData,
            "replacement provider report exceeds byte limit",
        )
        .into());
    }
    Ok(replacement)
}
