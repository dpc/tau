//! Interactive finite-attempt protocol fixture. Retry initiation is always
//! explicit: this driver owns neither a clock nor a scheduling policy.

use super::*;

/// Content-free first-attempt metadata for direct manual-loop fixtures.
pub(crate) fn initial_preparation(
    prompt: &tau_proto::AgentPromptCreated,
    admission_id: &str,
) -> tau_proto::ProviderAttemptPreparation {
    tau_proto::ProviderAttemptPreparation {
        admission_id: admission_id.to_owned(),
        agent_id: prompt.agent_id.clone(),
        session_id: prompt.session_id.clone(),
        episode_id: prompt.agent_prompt_id.clone(),
        agent_prompt_id: prompt.agent_prompt_id.clone(),
        model: prompt.model.clone(),
        operation: prompt.operation,
        attempt: tau_proto::ProviderAttempt::ONE,
        mode: tau_proto::ProviderAttemptPreparationMode::Initial,
    }
}

/// Sends one exact harness frame without repeating Configure.
pub(super) fn send_frame(input: &BlockingInput, frame: HarnessOutputMessage) {
    let mut bytes = Vec::new();
    {
        let mut writer = HarnessOutputWriter::new(&mut bytes);
        writer.write_message(&frame).expect("fixture frame");
        writer.flush().expect("fixture flush");
    }
    input.push(bytes);
}

/// Admits one first attempt on an already-running transport. This helper does
/// not retry failures or pre-send execution before the actual Ready grant.
pub(super) fn execute_first_on(
    input: &BlockingInput,
    output: &SharedWriter,
    prompt: tau_proto::AgentPromptCreated,
) {
    let preparation = initial_preparation(&prompt, &format!("fixture-{}", prompt.agent_prompt_id));
    send_frame(
        input,
        live_event(
            1,
            Event::AgentProviderAttemptPrepareRequested(preparation.clone()),
        ),
    );
    wait_for_runtime_frames(output, |frames| {
        frames.iter().any(|frame| {
            matches!(
                input_event(frame), Some(Event::ProviderAttemptAdmissionReported(report))
                if report.admission_id == preparation.admission_id
                    && report.stage == tau_proto::ProviderAttemptAdmissionStage::Ready
            )
        })
    });
    send_frame(
        input,
        live_event(
            2,
            Event::AgentProviderAttemptExecuteRequested(tau_proto::ProviderAttemptExecute {
                admission_id: preparation.admission_id,
                prompt,
            }),
        ),
    );
}

/// One real provider runtime with caller-controlled harness frames.
pub(crate) struct FiniteProvider {
    /// Caller-controlled inbound frame stream.
    pub(super) input: BlockingInput,
    /// Complete outbound frames retained for protocol assertions.
    pub(super) output: SharedWriter,
    /// Actual runtime thread joined during explicit shutdown.
    worker: Option<thread::JoinHandle<Result<(), String>>>,
    /// Monotonic token source, independent of logical attempt ordinals.
    next_admission: u64,
}

impl FiniteProvider {
    /// Starts the actual extension registration and finite worker pipeline.
    pub(crate) fn start(
        profiles: BuiltinProviderProfiles,
        limit: usize,
        executor: PromptExecutor,
    ) -> Self {
        Self::start_with_runner(move |reader, writer| {
            let reload = profiles.clone();
            run_inner_with_prompt_executor(
                reader,
                writer,
                profiles,
                move |_| reload.clone(),
                limit,
                executor,
            )
            .map_err(|error| error.to_string())
        })
    }

    /// Starts a real runtime with custom tracing, reload, or worker
    /// effects. The callback owns the runtime, never the protocol handshake.
    pub(crate) fn start_with_runner(
        run: impl FnOnce(BlockingInput, SharedWriter) -> Result<(), String> + Send + 'static,
    ) -> Self {
        Self::start_with_configuration(Vec::new(), run)
    }

    /// Starts with caller-selected configuration, still waiting for the real
    /// Ready boundary before any attempt may be prepared.
    pub(crate) fn start_with_configuration(
        configuration: Vec<HarnessOutputMessage>,
        run: impl FnOnce(BlockingInput, SharedWriter) -> Result<(), String> + Send + 'static,
    ) -> Self {
        assert!(
            configuration
                .iter()
                .all(|frame| matches!(frame, HarnessOutputMessage::Configure(_)))
        );
        let input = BlockingInput::default();
        let output = SharedWriter::default();
        input.push(encode_frames(&configuration));
        let reader = input.clone();
        let writer = output.clone();
        let worker = thread::spawn(move || run(reader, writer));
        wait_for_runtime_frames(&output, |frames| {
            frames
                .iter()
                .any(|frame| matches!(frame, HarnessInputMessage::Ready(_)))
        });
        Self {
            input,
            output,
            worker: Some(worker),
            next_admission: 0,
        }
    }

    /// Sends exactly one frame; unlike the legacy codec, never adds Configure.
    pub(crate) fn send(&self, frame: HarnessOutputMessage) {
        send_frame(&self.input, frame);
    }

    /// Reserves content-free ownership without waiting for a capacity grant.
    pub(crate) fn prepare(
        &mut self,
        prompt: &tau_proto::AgentPromptCreated,
        episode: tau_proto::AgentPromptId,
        attempt: u32,
        mode: tau_proto::ProviderAttemptPreparationMode,
    ) -> tau_proto::ProviderAttemptPreparation {
        if let tau_proto::ProviderAttemptPreparationMode::Automatic {
            previous_agent_prompt_id,
        }
        | tau_proto::ProviderAttemptPreparationMode::Manual {
            previous_agent_prompt_id,
        } = &mode
        {
            assert_ne!(
                previous_agent_prompt_id, &prompt.agent_prompt_id,
                "successors need fresh IDs"
            );
        }
        self.next_admission += 1;
        let request = tau_proto::ProviderAttemptPreparation {
            admission_id: format!("fixture-{}", self.next_admission),
            agent_id: prompt.agent_id.clone(),
            session_id: prompt.session_id.clone(),
            episode_id: episode,
            agent_prompt_id: prompt.agent_prompt_id.clone(),
            model: prompt.model.clone(),
            operation: prompt.operation,
            attempt: tau_proto::ProviderAttempt::new(attempt).expect("positive ordinal"),
            mode,
        };
        self.send(live_event(
            1,
            Event::AgentProviderAttemptPrepareRequested(request.clone()),
        ));
        request
    }

    /// Waits for a specific public admission boundary, retaining all other
    /// output for assertions or caller-controlled Secret responses.
    pub(crate) fn await_stage(
        &self,
        request: &tau_proto::ProviderAttemptPreparation,
        stage: tau_proto::ProviderAttemptAdmissionStage,
    ) -> Vec<HarnessInputMessage> {
        wait_for_runtime_frames(&self.output, |frames| {
            frames.iter().any(|frame| {
                matches!(input_event(frame), Some(Event::ProviderAttemptAdmissionReported(report))
                if report.admission_id == request.admission_id && report.stage == stage)
            })
        })
    }

    /// Executes an already-ready token. It does not invent or retain
    /// successors.
    pub(crate) fn execute(
        &self,
        request: &tau_proto::ProviderAttemptPreparation,
        prompt: tau_proto::AgentPromptCreated,
    ) {
        self.await_stage(request, tau_proto::ProviderAttemptAdmissionStage::Ready);
        assert_eq!(request.agent_prompt_id, prompt.agent_prompt_id);
        self.send(live_event(
            2,
            Event::AgentProviderAttemptExecuteRequested(tau_proto::ProviderAttemptExecute {
                admission_id: request.admission_id.clone(),
                prompt,
            }),
        ));
    }

    /// Convenience for a first attempt; split preparation is required for
    /// credential-order and capacity tests.
    pub(crate) fn execute_first(&mut self, prompt: tau_proto::AgentPromptCreated) {
        let request = self.prepare(
            &prompt,
            prompt.agent_prompt_id.clone(),
            1,
            tau_proto::ProviderAttemptPreparationMode::Initial,
        );
        self.execute(&request, prompt);
    }

    /// Waits for the one public finite outcome of a caller-supplied attempt.
    pub(crate) fn await_outcome(&self, prompt: &tau_proto::AgentPromptId) -> Event {
        let frames = wait_for_runtime_frames(&self.output, |frames| {
            frames.iter().any(|frame| match input_event(frame) {
                Some(Event::ProviderAttemptFailedReported(report)) => {
                    &report.agent_prompt_id == prompt
                }
                Some(Event::ProviderResponseFinishedReported(report)) => {
                    &report.agent_prompt_id == prompt
                }
                _ => false,
            })
        });
        frames
            .iter()
            .find_map(|frame| match input_event(frame) {
                Some(Event::ProviderAttemptFailedReported(report))
                    if &report.agent_prompt_id == prompt =>
                {
                    Some(Event::ProviderAttemptFailedReported(report.clone()))
                }
                Some(Event::ProviderResponseFinishedReported(report))
                    if &report.agent_prompt_id == prompt =>
                {
                    Some(Event::ProviderResponseFinishedReported(report.clone()))
                }
                _ => None,
            })
            .expect("finite outcome")
    }

    /// Closes input, joins the runtime, and returns every outbound frame.
    pub(crate) fn finish(mut self) -> Vec<HarnessInputMessage> {
        self.input.close();
        self.worker
            .take()
            .expect("worker")
            .join()
            .expect("provider thread")
            .expect("provider");
        decode_frames(&self.output.bytes())
    }
}

impl Drop for FiniteProvider {
    fn drop(&mut self) {
        self.input.close();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

/// Cancellation retires content-free grants without manufacturing executions;
/// only the executing attempt emits a terminal, at its captured ordinal.
pub(super) fn assert_mixed_state_shutdown(shutdown: MixedStateShutdown) {
    let (started_tx, started_rx) = mpsc::channel();
    let executor: PromptExecutor = Arc::new(move |execution| {
        let (canceled_tx, canceled_rx) = mpsc::channel();
        let _waker = execution.cancellation.register_abort_waker(
            &execution.job.agent_prompt_id,
            execution.job.cancel_generation,
            Arc::new(move || {
                let _ = canceled_tx.send(());
            }),
        );
        started_tx
            .send(execution.job.agent_prompt_id.clone())
            .expect("started");
        canceled_rx
            .recv_timeout(MIXED_STATE_TIMEOUT)
            .expect("cancellation wake");
        // Exercise commit-side cancellation, not an already-canceled fake
        // terminal supplied by the worker.
        execution
            .frame_writer()
            .send_report(HarnessInputMessage::emit_transient(
                Event::ProviderResponseFinishedReported(simple_finished(
                    execution.job.agent_prompt_id.clone(),
                    execution.job.prompt.agent_id.clone(),
                    execution.job.prompt.originator.clone(),
                    "late success must be canceled",
                )),
            ))
            .expect("terminal");
    });
    let mut runtime = FiniteProvider::start(BuiltinProviderProfiles::default(), 2, executor);
    let active = prompt();
    let request = runtime.prepare(
        &active,
        active.agent_prompt_id.clone(),
        4,
        tau_proto::ProviderAttemptPreparationMode::Initial,
    );
    runtime.execute(&request, active.clone());
    assert_eq!(
        started_rx
            .recv_timeout(MIXED_STATE_TIMEOUT)
            .expect("active"),
        active.agent_prompt_id
    );
    let mut reserved = active.clone();
    reserved.agent_prompt_id = "mixed-reserved".parse().expect("reserved ID");
    let ready = runtime.prepare(
        &reserved,
        reserved.agent_prompt_id.clone(),
        1,
        tau_proto::ProviderAttemptPreparationMode::Initial,
    );
    runtime.await_stage(&ready, tau_proto::ProviderAttemptAdmissionStage::Ready);
    let mut queued = active.clone();
    queued.agent_prompt_id = "mixed-prepared".parse().expect("prepared ID");
    let prepared = runtime.prepare(
        &queued,
        queued.agent_prompt_id.clone(),
        1,
        tau_proto::ProviderAttemptPreparationMode::Initial,
    );
    let frames = runtime.await_stage(
        &prepared,
        tau_proto::ProviderAttemptAdmissionStage::Prepared,
    );
    assert!(!frames.iter().any(|frame| matches!(
        input_event(frame), Some(Event::ProviderAttemptAdmissionReported(report))
        if report.admission_id == prepared.admission_id
            && report.stage == tau_proto::ProviderAttemptAdmissionStage::Ready
    )));
    match shutdown {
        MixedStateShutdown::GlobalCancel => runtime.send(live_event(
            3,
            Event::UiCancelPrompt(tau_proto::UiCancelPrompt {
                session_id: active.session_id.clone(),
                target_agent_id: None,
                agent_prompt_id: None,
            }),
        )),
        MixedStateShutdown::Eof => runtime.input.close(),
    }
    let Event::ProviderResponseFinishedReported(terminal) =
        runtime.await_outcome(&active.agent_prompt_id)
    else {
        panic!("one canceled execution");
    };
    assert_eq!(terminal.error.as_deref(), Some("(cancelled by harness)"));
    assert_eq!(terminal.provider_attempt.get(), 4);
    assert!(terminal.output_items.is_empty());
    let frames = runtime.finish();
    assert!(started_rx.try_recv().is_err());
    assert_eq!(
        frames
            .iter()
            .filter(|frame| matches!(
                input_event(frame),
                Some(
                    Event::ProviderResponseFinishedReported(_)
                        | Event::ProviderAttemptFailedReported(_)
                )
            ))
            .count(),
        1
    );
}

/// Failed context is never held for automatic execution. Only an explicit fresh
/// grant can start the next finite attempt, with the harness's ordinal.
#[test]
fn finite_failure_waits_for_explicit_fresh_successor() {
    let (sent, received) = mpsc::channel();
    let executor: PromptExecutor = Arc::new(move |execution| {
        sent.send((
            execution.job.agent_prompt_id.clone(),
            execution.job.prompt.system_prompt.clone(),
        ))
        .expect("observed attempt");
        if execution.job.attempt == tau_proto::ProviderAttempt::ONE {
            send_worker_message(
                &execution.output_tx,
                &execution.output_waker,
                WorkerMessage::Retry {
                    job: Box::new(execution.job),
                    decision: RetryDecision::new(RetryClass::Transport),
                    live_detail: None,
                    canonical_unauthorized: false,
                    terminal_backend: None,
                },
            )
            .expect("finite failure");
        } else {
            let mut terminal = simple_finished(
                execution.job.agent_prompt_id.clone(),
                execution.job.prompt.agent_id.clone(),
                execution.job.prompt.originator.clone(),
                "done",
            );
            terminal.provider_attempt = tau_proto::ProviderAttempt::new(u32::MAX).expect("ordinal");
            execution
                .frame_writer()
                .send_report(HarnessInputMessage::emit_transient(
                    Event::ProviderResponseFinishedReported(terminal),
                ))
                .expect("finite success");
        }
    });
    let mut runtime = FiniteProvider::start(BuiltinProviderProfiles::default(), 1, executor);
    let first = prompt();
    runtime.execute_first(first.clone());
    assert!(matches!(
        runtime.await_outcome(&first.agent_prompt_id),
        Event::ProviderAttemptFailedReported(_)
    ));
    assert_eq!(received.recv().expect("first").0, first.agent_prompt_id);
    assert!(received.try_recv().is_err());
    let mut second = first.clone();
    second.agent_prompt_id = "sp-2".parse().expect("successor");
    second.system_prompt = "fresh materialization".to_owned();
    let request = runtime.prepare(
        &second,
        first.agent_prompt_id.clone(),
        2,
        tau_proto::ProviderAttemptPreparationMode::Automatic {
            previous_agent_prompt_id: first.agent_prompt_id,
        },
    );
    runtime.execute(&request, second.clone());
    let Event::ProviderResponseFinishedReported(terminal) =
        runtime.await_outcome(&second.agent_prompt_id)
    else {
        panic!("successful successor");
    };
    assert_eq!(terminal.provider_attempt.get(), 2);
    assert_eq!(
        received.recv().expect("second"),
        (second.agent_prompt_id, second.system_prompt)
    );
    let frames = runtime.finish();
    assert_eq!(
        frames
            .iter()
            .filter(|frame| matches!(
                input_event(frame),
                Some(Event::ProviderAttemptFailedReported(_))
            ))
            .count(),
        1
    );
}

/// Ready grants consume capacity even before materialization. Release is
/// idempotent, and a released token cannot start a remote attempt.
#[test]
fn ready_capacity_release_is_single_use_without_prompt_retention() {
    let (sent, received) = mpsc::channel();
    let executor: PromptExecutor = Arc::new(move |execution| {
        sent.send(execution.job.agent_prompt_id.clone())
            .expect("observed attempt");
        execution
            .frame_writer()
            .send_report(HarnessInputMessage::emit_transient(
                Event::ProviderResponseFinishedReported(simple_finished(
                    execution.job.agent_prompt_id.clone(),
                    execution.job.prompt.agent_id.clone(),
                    execution.job.prompt.originator.clone(),
                    "done",
                )),
            ))
            .expect("terminal");
    });
    let mut runtime = FiniteProvider::start(BuiltinProviderProfiles::default(), 1, executor);
    let first = prompt();
    let one = runtime.prepare(
        &first,
        first.agent_prompt_id.clone(),
        1,
        tau_proto::ProviderAttemptPreparationMode::Initial,
    );
    runtime.await_stage(&one, tau_proto::ProviderAttemptAdmissionStage::Ready);
    let mut second = first.clone();
    second.agent_prompt_id = "sp-2".parse().expect("second");
    let two = runtime.prepare(
        &second,
        second.agent_prompt_id.clone(),
        1,
        tau_proto::ProviderAttemptPreparationMode::Initial,
    );
    let frames = runtime.await_stage(&two, tau_proto::ProviderAttemptAdmissionStage::Prepared);
    assert!(!frames.iter().any(|frame| matches!(
        input_event(frame), Some(Event::ProviderAttemptAdmissionReported(report))
        if report.admission_id == two.admission_id && report.stage == tau_proto::ProviderAttemptAdmissionStage::Ready
    )));
    assert!(received.try_recv().is_err());
    for _ in 0..2 {
        runtime.send(live_event(
            3,
            Event::AgentProviderAttemptReleaseRequested(tau_proto::ProviderAttemptRelease {
                admission_id: one.admission_id.clone(),
            }),
        ));
    }
    runtime.execute(&one, first);
    runtime.execute(&two, second.clone());
    assert!(matches!(
        runtime.await_outcome(&second.agent_prompt_id),
        Event::ProviderResponseFinishedReported(_)
    ));
    runtime.execute(&two, second.clone());
    let frames = runtime.finish();
    assert_eq!(
        received.try_iter().collect::<Vec<_>>(),
        vec![second.agent_prompt_id]
    );
    assert_eq!(
        frames
            .iter()
            .filter(|frame| matches!(
                input_event(frame),
                Some(Event::ProviderResponseFinishedReported(_))
            ))
            .count(),
        1
    );
}

/// Canceling a content-free queued attempt releases only that reservation. A
/// later fresh identity can execute, but the canceled token cannot be reused.
#[test]
fn targeted_queued_cancellation_allows_fresh_attempt_not_token_reuse() {
    let (sent, received) = mpsc::channel();
    let executor: PromptExecutor = Arc::new(move |execution| {
        sent.send(execution.job.agent_prompt_id.clone())
            .expect("execution");
        execution
            .frame_writer()
            .send_report(HarnessInputMessage::emit_transient(
                Event::ProviderResponseFinishedReported(simple_finished(
                    execution.job.agent_prompt_id.clone(),
                    execution.job.prompt.agent_id.clone(),
                    execution.job.prompt.originator.clone(),
                    "done",
                )),
            ))
            .expect("terminal");
    });
    let mut runtime = FiniteProvider::start(BuiltinProviderProfiles::default(), 1, executor);
    let first = prompt();
    let one = runtime.prepare(
        &first,
        first.agent_prompt_id.clone(),
        1,
        tau_proto::ProviderAttemptPreparationMode::Initial,
    );
    runtime.await_stage(&one, tau_proto::ProviderAttemptAdmissionStage::Ready);
    let mut canceled = first.clone();
    canceled.agent_prompt_id = "canceled-reservation".parse().expect("ID");
    let two = runtime.prepare(
        &canceled,
        canceled.agent_prompt_id.clone(),
        1,
        tau_proto::ProviderAttemptPreparationMode::Initial,
    );
    runtime.await_stage(&two, tau_proto::ProviderAttemptAdmissionStage::Prepared);
    runtime.send(live_event(
        3,
        Event::UiCancelPrompt(tau_proto::UiCancelPrompt {
            session_id: canceled.session_id.clone(),
            target_agent_id: None,
            agent_prompt_id: Some(canceled.agent_prompt_id.clone()),
        }),
    ));
    runtime.send(live_event(
        4,
        Event::AgentProviderAttemptReleaseRequested(tau_proto::ProviderAttemptRelease {
            admission_id: one.admission_id,
        }),
    ));
    let mut fresh = first.clone();
    fresh.agent_prompt_id = "fresh-reservation".parse().expect("ID");
    runtime.execute_first(fresh.clone());
    runtime.await_outcome(&fresh.agent_prompt_id);
    runtime.send(live_event(
        5,
        Event::AgentProviderAttemptExecuteRequested(tau_proto::ProviderAttemptExecute {
            admission_id: two.admission_id.clone(),
            prompt: canceled,
        }),
    ));
    let frames = runtime.finish();
    assert_eq!(
        received.try_iter().collect::<Vec<_>>(),
        vec![fresh.agent_prompt_id]
    );
    assert!(!frames.iter().any(|frame| matches!(
        input_event(frame), Some(Event::ProviderAttemptAdmissionReported(report))
        if report.admission_id == two.admission_id
            && report.stage == tau_proto::ProviderAttemptAdmissionStage::Ready
    )));
    assert_eq!(
        frames
            .iter()
            .filter(|frame| matches!(
                input_event(frame),
                Some(Event::ProviderResponseFinishedReported(_))
            ))
            .count(),
        1
    );
}
