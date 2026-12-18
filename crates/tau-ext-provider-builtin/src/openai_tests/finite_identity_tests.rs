//! Account continuity through the finite admission and execution protocol.

use tau_proto::{ProviderAttemptPreparationMode as Mode, ProviderRetryCategory};

use super::*;

#[test]
fn chatgpt_retries_pin_first_available_account() {
    let login = |access: &str, account: &str| {
        profiles_with_chatgpt_auth(OpenAiAuth {
            access_token: access.to_owned(),
            account_id: Some(account.to_owned()),
            ..chatgpt_auth()
        })
    };
    assert_continuity(
        prompt(),
        login("first", "a"),
        login("fresh", "a"),
        login("other", "b"),
    );
}

#[test]
fn grok_retries_pin_first_available_subject() {
    use crate::tests::grok::login_profiles;

    let mut created = prompt();
    created.model = model_id("grok", "grok-4.7");
    assert_continuity(
        created,
        login_profiles("first", "subject-a"),
        login_profiles("fresh", "subject-a"),
        login_profiles("other", "subject-b"),
    );
}

fn assert_continuity(
    mut created: tau_proto::AgentPromptCreated,
    a: BuiltinProviderProfiles,
    refreshed: BuiltinProviderProfiles,
    b: BuiltinProviderProfiles,
) {
    let missing = BuiltinProviderProfiles::default();
    for (profiles, manual_probe, refuse) in [
        ([&missing, &a, &b], false, true),
        ([&missing, &a, &refreshed], false, false),
        ([&missing, &a, &b], true, true),
        ([&a, &missing, &b], false, true),
        ([&a, &b, &refreshed], true, false),
        ([&a, &b, &b], true, true),
    ] {
        let current = Arc::new(Mutex::new(a.clone()));
        let loader = Arc::clone(&current);
        let attempts = Arc::new(AtomicUsize::new(0));
        let observed = Arc::clone(&attempts);
        let executor: PromptExecutor = Arc::new(move |execution| {
            observed.fetch_add(1, Ordering::SeqCst);
            let class = match &execution.job.backend {
                PromptBackend::Unavailable { .. } => RetryClass::Auth,
                PromptBackend::Responses(_) | PromptBackend::Grok { .. } => RetryClass::Transport,
                _ => panic!("unexpected backend"),
            };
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
        });
        let startup = a.clone();
        let mut runtime =
            finite_attempt::FiniteProvider::start_with_runner(move |input, output| {
                run_inner_with_prompt_executor(
                    input,
                    output,
                    startup,
                    move |_| loader.lock().expect("mutable profiles").clone(),
                    1,
                    executor,
                )
                .map_err(|error| error.to_string())
            });

        let episode: tau_proto::AgentPromptId = "pin-1".parse().expect("prompt ID");
        for (ordinal, profile) in (1..=3).zip(profiles) {
            *current.lock().expect("mutable profiles") = profile.clone();
            let previous_agent_prompt_id = created.agent_prompt_id.clone();
            created.agent_prompt_id = format!("pin-{ordinal}").parse().expect("prompt ID");
            let mode = match ordinal {
                1 => Mode::Initial,
                2 if manual_probe => Mode::Manual {
                    previous_agent_prompt_id,
                },
                _ => Mode::Automatic {
                    previous_agent_prompt_id,
                },
            };
            let request = runtime.prepare(&created, episode.clone(), ordinal, mode);
            runtime.execute(&request, created.clone());
            let outcome = runtime.await_outcome(&created.agent_prompt_id);
            if ordinal == 3 && refuse {
                assert!(
                    matches!(outcome, Event::ProviderResponseFinishedReported(report)
                    if report.error.as_deref() == Some("provider account continuity changed; automatic retry refused"))
                );
            } else {
                let expected = if profile.providers.is_empty() {
                    ProviderRetryCategory::Auth
                } else {
                    ProviderRetryCategory::Transport
                };
                assert!(
                    matches!(outcome, Event::ProviderAttemptFailedReported(report)
                    if report.category == expected)
                );
            }
        }
        let frames = runtime.finish();
        assert_eq!(attempts.load(Ordering::SeqCst), if refuse { 2 } else { 3 });
        assert_eq!(
            frames.iter().any(|frame| matches!(input_event(frame),
            Some(Event::ProviderPromptSubmittedReported(report))
                if report.agent_prompt_id == created.agent_prompt_id)),
            !refuse
        );
    }
}
