//! All builtin routing families obey the same single-attempt handshake.

use super::*;

#[test]
fn finite_successors_preserve_all_builtin_routing_families() {
    let mut profiles = profiles_with_chatgpt_auth(chatgpt_auth());
    profiles.providers.insert(
        ProviderName::new("generic"),
        BuiltinProviderProfile::ChatCompletions(ChatCompletionsProvider {
            base_url: "https://generic.invalid/v1".to_owned(),
            api_key: "generic-key".to_owned(),
            models: vec![chat_model("generic-model")],
            ..Default::default()
        }),
    );
    profiles.providers.insert(
        ProviderName::new("router"),
        BuiltinProviderProfile::OpenRouter(OpenRouterProfile {
            cache_diagnostics: Default::default(),
            api_key: "router-key".to_owned(),
            models: vec![chat_model("router-model")],
        }),
    );
    let (sent, received) = mpsc::channel();
    let executor: PromptExecutor = Arc::new(move |execution| {
        let family = execution.job.prompt.model.provider.as_str();
        let (class, route_matches) = match (family, &execution.job.backend) {
            ("chatgpt", PromptBackend::Responses(config)) => (
                RetryClass::Transport,
                config.credentials_match("access", Some("account")),
            ),
            (
                "generic",
                PromptBackend::ChatCompletions {
                    provider,
                    model_index,
                },
            ) => (
                RetryClass::Overload,
                provider.base_url == "https://generic.invalid/v1"
                    && provider
                        .models
                        .get(*model_index)
                        .is_some_and(|model| model.id.as_str() == "generic-model"),
            ),
            (
                "router",
                PromptBackend::ChatCompletions {
                    provider,
                    model_index,
                },
            ) => (
                RetryClass::Unknown,
                provider.base_url == "https://openrouter.ai/api/v1"
                    && provider.api_key == "router-key"
                    && provider
                        .models
                        .get(*model_index)
                        .is_some_and(|model| model.id.as_str() == "router-model"),
            ),
            _ => (RetryClass::Unknown, false),
        };
        // A route mismatch must not strand the runtime waiting for PromptDone.
        let _ = sent.send((
            family.to_owned(),
            execution.job.agent_prompt_id.clone(),
            execution.job.attempt,
            route_matches,
        ));
        if execution.job.attempt == tau_proto::ProviderAttempt::ONE {
            send_worker_message(
                &execution.output_tx,
                &execution.output_waker,
                WorkerMessage::Retry {
                    job: Box::new(execution.job),
                    decision: RetryDecision::new(class),
                    live_detail: None,
                    canonical_unauthorized: false,
                    terminal_backend: None,
                },
            )
            .expect("finite failure");
        } else {
            execution
                .frame_writer()
                .send_report(HarnessInputMessage::emit_transient(
                    Event::ProviderResponseFinishedReported(simple_finished(
                        execution.job.agent_prompt_id.clone(),
                        execution.job.prompt.agent_id.clone(),
                        execution.job.prompt.originator.clone(),
                        "family done",
                    )),
                ))
                .expect("terminal");
        }
    });
    let mut runtime = finite_attempt::FiniteProvider::start(profiles, 3, executor);
    for (family, model) in [
        ("chatgpt", prompt().model.model),
        ("generic", ModelName::new("generic-model")),
        ("router", ModelName::new("router-model")),
    ] {
        let mut first = prompt();
        first.agent_prompt_id = format!("{family}-1").parse().expect("first ID");
        first.model = model_id(family, model.as_str());
        runtime.execute_first(first.clone());
        assert!(matches!(
            runtime.await_outcome(&first.agent_prompt_id),
            Event::ProviderAttemptFailedReported(_)
        ));
        assert_eq!(
            received
                .recv_timeout(Duration::from_secs(5))
                .expect("first route observation"),
            (
                family.to_owned(),
                first.agent_prompt_id.clone(),
                tau_proto::ProviderAttempt::ONE,
                true,
            ),
            "first {family} attempt must use its configured route"
        );
        assert!(
            received.try_recv().is_err(),
            "provider must not initiate another attempt"
        );
        let mut second = first.clone();
        second.agent_prompt_id = format!("{family}-2").parse().expect("successor ID");
        let prepared = runtime.prepare(
            &second,
            first.agent_prompt_id.clone(),
            2,
            tau_proto::ProviderAttemptPreparationMode::Automatic {
                previous_agent_prompt_id: first.agent_prompt_id,
            },
        );
        runtime.execute(&prepared, second.clone());
        let Event::ProviderResponseFinishedReported(terminal) =
            runtime.await_outcome(&second.agent_prompt_id)
        else {
            panic!("second finite attempt must finish");
        };
        assert_eq!(terminal.provider_attempt.get(), 2);
        assert_eq!(
            received
                .recv_timeout(Duration::from_secs(5))
                .expect("second route observation"),
            (
                family.to_owned(),
                second.agent_prompt_id,
                tau_proto::ProviderAttempt::new(2).expect("ordinal"),
                true,
            ),
            "second {family} attempt must use its configured route"
        );
    }
    let frames = runtime.finish();
    for count in [
        frames
            .iter()
            .filter(|frame| {
                matches!(
                    input_event(frame),
                    Some(Event::ProviderAttemptFailedReported(_))
                )
            })
            .count(),
        frames
            .iter()
            .filter(|frame| {
                matches!(
                    input_event(frame),
                    Some(Event::ProviderResponseFinishedReported(_))
                )
            })
            .count(),
    ] {
        assert_eq!(count, 3);
    }
}
