//! Feature-only UI driver for one causal manual retry after canonical failure.

use std::sync::{Arc, Mutex};
use std::time::Instant;

use tau_core::{Connection, ConnectionOrigin, PendingConnectionMetadata};
use tau_proto::{ClientKind, Event, EventSelector, HarnessInputMessage, HarnessOutputMessage};

use crate::error::HarnessError;
use crate::event::{HarnessEvent, SynchronousSink};
use crate::harness::Harness;

/// Observes committed failure and queues one UI request without reentering the
/// publication callback. The ordinary harness event loop performs the claim.
pub(super) struct TestProviderRetry {
    /// Real in-memory UI connection receiving the requester-directed result.
    connection_id: tau_proto::ConnectionId,
    /// Lifecycle evidence used to reject a fixture that recovered by timer
    /// only.
    observation: Arc<Mutex<RetryObservation>>,
}

/// Closed accounting for the feature fixture's single manual interaction.
#[derive(Default)]
struct RetryObservation {
    /// Number of live canonical failures observed.
    failures: usize,
    /// Number of requests queued through ordinary harness ingress.
    requested: usize,
    /// Number of correlated requester-directed results.
    results: usize,
    /// Number of correlated, accepted claims for the exact failed agent.
    accepted: usize,
    /// Exact durable owner selected from the first canonical failure.
    target: Option<tau_proto::AgentId>,
    /// Transport or correlation failure that must not be hidden by later
    /// success.
    error: Option<String>,
}

impl TestProviderRetry {
    /// Registers a live-only observer before the fixture dispatches user work.
    pub(super) fn connect(
        harness: &mut Harness,
        request_id: tau_proto::RetryPromptRequestId,
    ) -> Result<Self, HarnessError> {
        let connection_id = tau_proto::ConnectionId::parse("__test_provider_retry_ui")
            .expect("fixed fixture connection id");
        let observation = Arc::new(Mutex::new(RetryObservation::default()));
        let sink_observation = Arc::clone(&observation);
        let source = connection_id.clone();
        let session_id = harness.session_runtime.current_session_id.clone();
        let tx = harness.runtime_io.tx.clone();
        harness.runtime_io.bus.connect(Connection::new(
            PendingConnectionMetadata {
                id: Some(connection_id.clone()),
                name: "test_provider_retry_ui"
                    .parse()
                    .expect("fixed fixture name"),
                kind: ClientKind::Ui,
                origin: ConnectionOrigin::InMemory,
            },
            Box::new(SynchronousSink::new(move |routed| {
                let HarnessOutputMessage::Deliver(delivery) = routed.frame else {
                    return;
                };
                if delivery.is_replay() {
                    return;
                }
                let mut observation = sink_observation.lock().expect("retry observation");
                match delivery.event() {
                    Event::ProviderAttemptFailed(failed) => {
                        observation.failures += 1;
                        if observation.requested != 0 {
                            return;
                        }
                        observation.target = Some(failed.agent_id.clone());
                        observation.requested += 1;
                        let message = HarnessInputMessage::emit_transient(Event::UiRetryPrompt(
                            tau_proto::UiRetryPrompt {
                                request_id: request_id.clone(),
                                session_id: session_id.clone(),
                                target_agent_id: Some(failed.agent_id.clone()),
                                agent_prompt_id: Some(failed.agent_prompt_id.clone()),
                            },
                        ));
                        let encoded = tau_proto::encode_message_to_vec(&message)
                            .expect("typed fixture request encodes");
                        let frame_bytes =
                            tau_proto::ProtocolMessageBytes::new(encoded.len() as u64)
                                .expect("encoded request is nonempty");
                        // Publication completion installs the retry owner
                        // before the event loop receives this queued UI
                        // request.
                        if tx
                            .send(HarnessEvent::FromConnection {
                                connection_id: source.clone(),
                                message: Box::new(message),
                                frame_bytes,
                                decoded_at: Instant::now(),
                            })
                            .is_err()
                        {
                            observation.error = Some("retry ingress closed".to_owned());
                        }
                    }
                    Event::UiRetryPromptResult(result) if result.request_id == request_id => {
                        observation.results += 1;
                        if result.target_agent_id == observation.target
                            && result.status == Some(tau_proto::RetryPromptStatus::Accepted)
                        {
                            observation.accepted += 1;
                        } else {
                            observation.error =
                                Some(format!("manual retry rejected: {}", result.message));
                        }
                    }
                    _ => {}
                }
            })),
        ));
        if let Err(error) = harness.runtime_io.bus.set_subscriptions(
            &connection_id,
            Vec::new(),
            vec![EventSelector::Exact(
                tau_proto::EventName::PROVIDER_ATTEMPT_FAILED,
            )],
        ) {
            harness.runtime_io.bus.disconnect(&connection_id);
            return Err(HarnessError::Route(error));
        }
        // Bus registration alone does not admit UI ingress. Queue its normal
        // protocol handshake before the interaction can emit the first failure.
        let hello = HarnessInputMessage::Hello(tau_proto::Hello {
            declaration_inspection: false,
            build_identity: None,
            protocol_version: tau_proto::PROTOCOL_VERSION,
            client_name: "test_provider_retry_ui".parse().expect("fixture name"),
            client_kind: ClientKind::Ui,
            expected_session_id: Some(harness.session_runtime.current_session_id.clone()),
            capabilities: Default::default(),
        });
        let encoded = tau_proto::encode_message_to_vec(&hello).expect("Hello encodes");
        harness
            .runtime_io
            .tx
            .send(HarnessEvent::FromConnection {
                connection_id: connection_id.clone(),
                message: Box::new(hello),
                frame_bytes: tau_proto::ProtocolMessageBytes::new(encoded.len() as u64)
                    .expect("Hello nonempty"),
                decoded_at: Instant::now(),
            })
            .map_err(|_| HarnessError::Participant("fixture UI ingress closed".to_owned()))?;
        Ok(Self {
            connection_id,
            observation,
        })
    }

    /// Retires the UI endpoint and verifies one accepted real manual claim.
    pub(super) fn finish(self, harness: &mut Harness) -> Result<(), HarnessError> {
        harness.runtime_io.bus.disconnect(&self.connection_id);
        let observation = self.observation.lock().expect("retry observation");
        if observation.failures != 1
            || observation.requested != 1
            || observation.results != 1
            || observation.accepted != 1
            || observation.error.is_some()
        {
            return Err(HarnessError::Participant(format!(
                "unexpected fixture retry lifecycle: failures={} requested={} results={} accepted={} error={:?}",
                observation.failures,
                observation.requested,
                observation.results,
                observation.accepted,
                observation.error,
            )));
        }
        Ok(())
    }
}
