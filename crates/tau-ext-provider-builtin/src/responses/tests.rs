use std::num::{NonZeroU32, NonZeroU64};
use std::sync::mpsc;
use std::{
    io as path_std_io, net as path_std_net, thread as path_std_thread, time as path_std_time,
};

use super::sampling::ResponsesResponseSampler;
use super::*;

/// Keep the documented GPT-6.1/6.2 public entries usable with Function tools,
/// legal effort levels, output limits, and all four base estimate categories.
#[test]
fn documented_gpt_6_responses_models_are_usable() {
    for (fixture, model_id, supports_none, prices) in [
        (
            include_str!("../../fixtures/provider-models/gpt-6.2-astra.json"),
            "gpt-6.2-astra",
            false,
            (8_000_000, 400_000, 10_000_000, 40_000_000),
        ),
        (
            include_str!("../../fixtures/provider-models/gpt-6.2-sol.json"),
            "gpt-6.2-sol",
            false,
            (2_000_000, 100_000, 2_500_000, 10_000_000),
        ),
        (
            include_str!("../../fixtures/provider-models/gpt-6.1-sol.json"),
            "gpt-6.1-sol",
            false,
            (2_000_000, 100_000, 2_500_000, 10_000_000),
        ),
        (
            include_str!("../../fixtures/provider-models/gpt-6.1-terra.json"),
            "gpt-6.1-terra",
            true,
            (1_000_000, 50_000, 1_250_000, 5_000_000),
        ),
    ] {
        let mut model: ResponsesModel = serde_json::from_str(fixture).expect("documented model");
        model
            .tags
            .push(tau_proto::ModelTag::new(tau_proto::AUDIO_RESULTS_TAG));
        let provider = ResponsesProvider {
            base_url: "https://api.openai.com/v1".into(),
            models: vec![model],
            ..ResponsesProvider::default()
        };
        provider
            .validate_reasoning_effort()
            .expect("legal effort map");
        provider
            .validate_local_summary_compaction()
            .expect("legal summary limits");
        let models = models_for_provider(&ProviderName::new("openai"), &provider);
        let model = &models[0];
        assert!(
            !model
                .tags
                .iter()
                .any(|tag| tag.as_str() == tau_proto::AUDIO_RESULTS_TAG)
        );
        assert_eq!(model.id.model.as_str(), model_id);
        assert_eq!(model.context_window.get(), 1_050_000);
        if model_id.starts_with("gpt-6.2-") {
            assert_eq!(model.max_input_tokens.expect("input cap").get(), 922_000);
        }
        assert_eq!(
            model.max_output_tokens.map(|tokens| tokens.get()),
            Some(128_000)
        );
        assert_eq!(
            model.supported_tool_types,
            vec![tau_proto::ToolType::Function]
        );
        assert!(model.supports_standalone_compaction);
        assert_eq!(
            model.efforts.contains(NativeReasoningEffort::None),
            supports_none
        );
        assert!(!model.efforts.contains(NativeReasoningEffort::Minimal));
        for level in [
            NativeReasoningEffort::Low,
            NativeReasoningEffort::Medium,
            NativeReasoningEffort::High,
            NativeReasoningEffort::XHigh,
            NativeReasoningEffort::Max,
        ] {
            assert!(model.efforts.contains(level));
        }
        let rates = model.estimated_api_cost_rates();
        assert_eq!(rates.uncached_input.as_micro_usd(), prices.0);
        assert_eq!(rates.cached_input.as_micro_usd(), prices.1);
        assert_eq!(
            rates.cache_write_input.expect("write rate").as_micro_usd(),
            prices.2
        );
        assert_eq!(rates.output.as_micro_usd(), prices.3);
    }
}

/// Maximum header bytes accepted by the local HTTP fixture.
const LOOPBACK_REQUEST_HEADER_LIMIT: usize = 64 * 1024;
/// Maximum body bytes accepted by the local HTTP fixture.
const LOOPBACK_REQUEST_BODY_LIMIT: usize = 1024 * 1024;
/// Maximum time the local HTTP fixture permits for one socket operation.
const LOOPBACK_SOCKET_TIMEOUT: path_std_time::Duration = path_std_time::Duration::from_secs(5);

/// Minimal borrowed projection used to exercise the production sampler seam.
#[derive(Default)]
struct FakeSamplingProgress<'a> {
    /// Cumulative byte count.
    bytes: u64,
    /// Whether the progress has yet to qualify for semantic timing.
    nonsemantic: bool,
    /// Assistant text.
    message: &'a str,
    /// Reasoning text.
    reasoning: &'a str,
    /// Optional assertion at entry to the borrowed display visitor.
    on_visit: Option<&'a dyn Fn()>,
}

impl sampling::SamplingProgress for FakeSamplingProgress<'_> {
    fn response_bytes_received(&self) -> u64 {
        self.bytes
    }

    fn has_timed_semantic_output(&self) -> bool {
        !self.nonsemantic
    }

    fn visit_display_output(
        &self,
        visit: &mut dyn FnMut(
            u32,
            tau_provider_responses::DisplayOutputKind,
            &str,
            tau_provider_responses::DisplayGeneration,
        ),
    ) {
        if let Some(on_visit) = self.on_visit {
            on_visit();
        }
        visit(
            0,
            tau_provider_responses::DisplayOutputKind::Message,
            self.message,
            Default::default(),
        );
        visit(
            1,
            tau_provider_responses::DisplayOutputKind::Reasoning,
            self.reasoning,
            Default::default(),
        );
    }
}

/// Disabled output-cost diagnostics must not add a delta-byte traversal to the
/// production sampler path.
#[test]
fn disabled_output_cost_sampler_performs_no_diagnostic_traversal() {
    let subscriber = tracing_subscriber::fmt()
        .with_env_filter("off")
        .without_time()
        .with_writer(path_std_io::sink)
        .finish();
    tracing::subscriber::with_default(subscriber, || {
        use crate::output_cost_observation::{reset_sampler_activity, sampler_activity};

        reset_sampler_activity();
        let prompt = crate::openai_tests::prompt();
        let mut sampler = ResponsesResponseSampler::new();
        let mut output = Vec::new();
        let mut writer = tau_proto::PeerOutputWriter::new(&mut output);
        sampler.flush_from(
            &prompt.agent_prompt_id,
            &prompt,
            &FakeSamplingProgress {
                bytes: 1,
                message: "a",
                ..Default::default()
            },
            &mut writer,
        );
        assert_eq!(sampler_activity(), (0, 0));
        assert_eq!(read_sampled_updates(&output)[0].deltas.len(), 1);
    });
}

/// The enabled materialization timer surrounds borrowed display extraction on
/// both the nonterminal due path and the terminal flush.
#[test]
fn output_cost_sampler_times_borrowed_display_extraction() {
    use crate::output_cost_observation::{reset_sampler_activity, sampler_activity};

    let subscriber = tracing_subscriber::fmt()
        .with_env_filter("provider-builtin.output-cost=trace")
        .without_time()
        .with_writer(path_std_io::sink)
        .finish();
    tracing::subscriber::with_default(subscriber, || {
        reset_sampler_activity();
        let prompt = crate::openai_tests::prompt();
        let mut sampler = ResponsesResponseSampler::new();
        let mut output = Vec::new();
        let mut writer = tau_proto::PeerOutputWriter::new(&mut output);

        sampler.emit_if_due_from(
            &prompt.agent_prompt_id,
            &prompt,
            &FakeSamplingProgress {
                bytes: 1,
                message: "a",
                on_visit: Some(&|| assert_eq!(sampler_activity(), (1, 0))),
                ..Default::default()
            },
            &mut writer,
        );
        assert_eq!(sampler_activity(), (1, 1));

        sampler.flush_from(
            &prompt.agent_prompt_id,
            &prompt,
            &FakeSamplingProgress {
                bytes: 2,
                message: "ab",
                on_visit: Some(&|| assert_eq!(sampler_activity(), (2, 1))),
                ..Default::default()
            },
            &mut writer,
        );
        assert_eq!(sampler_activity(), (2, 2));
        let updates = read_sampled_updates(&output);
        assert_eq!(updates.len(), 2);
        assert!(updates.iter().all(|update| update.deltas.len() == 1));
    });
}

fn read_sampled_updates(bytes: &[u8]) -> Vec<tau_proto::ProviderResponseUpdated> {
    let mut reader = tau_proto::HarnessInputReader::new(path_std_io::BufReader::new(bytes));
    let mut updates = Vec::new();
    while let Some(message) = reader.read_message().expect("decode response update") {
        let tau_proto::HarnessInputMessage::Emit(emit) = message else {
            panic!("sampler must emit a transient event");
        };
        let tau_proto::Event::ProviderResponseUpdatedReported(update) = *emit.event else {
            panic!("sampler must emit a provider update report");
        };
        updates.push(update);
    }
    updates
}

#[test]
fn oversized_response_sample_freezes_only_channels_with_missing_text() {
    struct Waker;
    impl crate::WorkerReportWaker for Waker {
        fn wake_provider_loop(&self) {}
    }

    let prompt = crate::openai_tests::prompt();
    let start = path_std_time::Instant::now();
    let mut sampler = ResponsesResponseSampler::new_at(start);
    let (tx, rx) = mpsc::channel();
    let mut sink = crate::WorkerReportSink {
        dispatch_to_first_semantic_us: None,
        tx,
        waker: Waker,
        worker_output_depth: None,
        cancel_generation: 0,
        agent_prompt_id: prompt.agent_prompt_id.clone(),
        attempt: tau_proto::ProviderAttempt::ONE,
    };
    let initial = "prefix";
    let mut oversized = format!(
        "{initial}{}",
        "x".repeat(tau_client::MAX_OUTBOUND_FRAME_BYTES as usize)
    );
    let mut sample = |tick, message: &str, reasoning: &str, terminal| {
        sampler.emit_from_at(
            &prompt.agent_prompt_id,
            &prompt,
            &FakeSamplingProgress {
                bytes: (message.len() + reasoning.len()) as u64,
                message,
                reasoning,
                ..Default::default()
            },
            &mut sink,
            start + sampling::RESPONSE_UPDATE_INTERVAL * tick,
            terminal,
        );
        let crate::WorkerMessage::Output { output, .. } = rx.try_recv().expect("due worker sample")
        else {
            panic!("expected worker report");
        };
        let output = crate::worker_report_sink::bound_provider_report(
            output,
            tau_client::MAX_OUTBOUND_FRAME_BYTES,
        )
        .expect("final admission");
        let tau_proto::HarnessInputMessage::Emit(emit) = output.into_message() else {
            panic!("expected transient event");
        };
        let tau_proto::Event::ProviderResponseUpdatedReported(update) = *emit.event else {
            panic!("expected response update");
        };
        update
    };
    let first = sample(0, initial, "r", false);
    assert_eq!(first.deltas.len(), 2);

    let suppressed = sample(1, &oversized, "r", false);
    assert_eq!(
        suppressed.deltas,
        [tau_proto::ProviderResponseTextDelta::Suppressed]
    );
    oversized.push('y');
    let resumed = sample(2, &oversized, "rλ", false);
    assert_eq!(
        resumed.deltas,
        [tau_proto::ProviderResponseTextDelta::ReasoningText {
            output_index: 1,
            kind: tau_proto::ReasoningTextKind::Full,
            text: "λ".to_owned(),
        }]
    );
    assert_eq!(
        resumed.response_stats.expect("later stats").previous,
        suppressed.response_stats.expect("suppressed stats").current,
    );
    oversized.push('z');
    assert!(
        sample(2, &oversized, "rλ", true).deltas.is_empty(),
        "terminal sampling must not append across the gap either"
    );
}

/// The production due-sample seam publishes borrowed message/reasoning
/// projections and slices multibyte suffixes from byte cursors.
#[test]
fn due_borrowed_projection_publishes_initial_and_unicode_suffix_deltas() {
    let prompt = crate::openai_tests::prompt();
    let mut sampler = ResponsesResponseSampler::new();
    let mut bytes = Vec::new();
    {
        let mut writer = tau_proto::PeerOutputWriter::new(&mut bytes);
        sampler.emit_if_due_from(
            &prompt.agent_prompt_id,
            &prompt,
            &FakeSamplingProgress {
                bytes: 2,
                message: "a",
                reasoning: "r",
                ..Default::default()
            },
            &mut writer,
        );
        sampler.last_emitted_at =
            Some(path_std_time::Instant::now() - sampling::RESPONSE_UPDATE_INTERVAL);
        sampler.emit_if_due_from(
            &prompt.agent_prompt_id,
            &prompt,
            &FakeSamplingProgress {
                bytes: 7,
                message: "a雪",
                reasoning: "rλ",
                ..Default::default()
            },
            &mut writer,
        );
    }
    let updates = read_sampled_updates(&bytes);
    assert_eq!(updates.len(), 2);
    assert_eq!(updates[0].deltas.len(), 2);
    assert_eq!(
        updates[1].deltas,
        vec![
            tau_proto::ProviderResponseTextDelta::Message {
                output_index: 0,
                text: "雪".to_owned(),
                phase: None,
            },
            tau_proto::ProviderResponseTextDelta::ReasoningText {
                output_index: 1,
                kind: tau_proto::ReasoningTextKind::Full,
                text: "λ".to_owned(),
            },
        ]
    );
}

/// Generic public Responses reports must carry the distinct full-replay backend
/// kind so private Codex cannot acquire their continuation authority.
#[test]
fn finished_response_uses_public_responses_backend_kind() {
    let prompt = crate::openai_tests::prompt();
    let provider = ResponsesProvider {
        base_url: "https://api.openai.com/v1".to_owned(),
        ..ResponsesProvider::default()
    };
    let response = finished(
        &prompt.agent_prompt_id,
        &prompt,
        &provider,
        Vec::new(),
        tau_proto::ProviderStopReason::Length,
        None,
        None,
        None,
        None,
        true,
        tau_proto::ProviderAttempt::ONE,
    );
    assert_eq!(
        response.backend.expect("backend").kind,
        tau_proto::ProviderBackendKind::PublicResponses
    );
}

/// The production public Responses adapter omits backend identity before
/// dispatch and retains it for both failed and successful reached requests.
#[test]
fn production_attempt_backend_metadata_tracks_actual_egress() {
    let prompt = crate::openai_tests::prompt();
    let model: ResponsesModel =
        serde_json::from_value(serde_json::json!({"id": "test-model"})).expect("model");
    let network = tau_provider::OutboundNetworkPolicy::from_environment(Default::default(), None);
    let mut bytes = Vec::new();
    let mut writer = tau_proto::PeerOutputWriter::new(&mut bytes);
    let pre_egress = run_prompt_attempt(
        &prompt.agent_prompt_id,
        &prompt,
        &ResponsesProvider {
            base_url: "not a URL".to_owned(),
            ..ResponsesProvider::default()
        },
        &model,
        false,
        &mut writer,
        &mut || false,
        &network,
        tau_proto::ProviderAttempt::ONE,
    );
    assert!(matches!(
        pre_egress,
        PromptAttemptOutcome::Retry {
            backend_reached: false,
            ..
        }
    ));

    let failed = run_loopback_attempt(
        &prompt,
        &model,
        "HTTP/1.1 400 Bad Request\r\ncontent-type: application/json\r\ncontent-length: 63\r\nconnection: close\r\n\r\n{\"error\":{\"code\":\"invalid_request_error\",\"message\":\"rejected\"}}",
    );
    assert!(matches!(
        failed,
        PromptAttemptOutcome::Terminal { finished, .. }
            if finished.backend.as_ref().is_some_and(|backend| {
                backend.kind == tau_proto::ProviderBackendKind::PublicResponses
            })
    ));

    let auth = run_loopback_attempt(
        &prompt,
        &model,
        "HTTP/1.1 401 Unauthorized\r\ncontent-type: application/json\r\ncontent-length: 36\r\nconnection: close\r\n\r\n{\"error\":{\"code\":\"invalid_api_key\"}}",
    );
    assert!(matches!(
        auth,
        PromptAttemptOutcome::Retry {
            decision,
            backend_reached: true,
            ..
        } if decision.class == tau_provider::retry_policy::RetryClass::Auth
    ));

    let body = "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_ok\",\"output\":[{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"done\"}]}]}}\n\n";
    let succeeded = run_loopback_attempt(
        &prompt,
        &model,
        &format!(
            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        ),
    );
    assert!(matches!(
        succeeded,
        PromptAttemptOutcome::Finished(finished)
            if finished.backend.as_ref().is_some_and(|backend| {
                backend.kind == tau_proto::ProviderBackendKind::PublicResponses
            })
    ));
}

/// Public Responses context rejection must cross the extension boundary as the
/// exact typed no-output Error terminal consumed by guarded harness recovery.
#[test]
fn production_context_rejection_exposes_guarded_recovery_facts() {
    let prompt = crate::openai_tests::prompt();
    let model: ResponsesModel =
        serde_json::from_value(serde_json::json!({"id": "test-model"})).expect("model");
    let sse_body = "data: {\"type\":\"response.failed\",\"response\":{\"error\":{\"code\":\"context_length_exceeded\"}}}\n\n";
    let http_body = "{\"error\":{\"code\":\"context_length_exceeded\"}}";
    let responses = [
        format!(
            "HTTP/1.1 400 Bad Request\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{http_body}",
            http_body.len()
        ),
        format!(
            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{sse_body}",
            sse_body.len()
        ),
    ];

    for response in responses {
        let outcome = run_loopback_attempt(&prompt, &model, &response);
        let PromptAttemptOutcome::Terminal { finished, progress } = outcome else {
            panic!("context rejection must cross as a terminal response");
        };
        assert_eq!(
            finished.failure_kind,
            Some(tau_proto::ProviderFailureKind::ContextWindowExceeded)
        );
        assert_eq!(finished.stop_reason, tau_proto::ProviderStopReason::Error);
        assert!(finished.output_items.is_empty());
        assert!(progress.output_items.is_empty());
        assert!(!progress.has_timed_semantic_output);
    }
}

/// Private output prohibits a retry, but not a diagnostic or accounting.
#[test]
fn incomplete_thinking_after_summary_progress_retains_usage() {
    let model: ResponsesModel =
        serde_json::from_value(serde_json::json!({"id": "test-model"})).expect("model");
    let mut prompt = crate::openai_tests::prompt();
    prompt.operation = tau_proto::PromptOperation::StandaloneCompaction;
    prompt.context = tau_proto::PromptContext {
        blocks: vec![tau_proto::ContextBlock::UserInput(
            tau_proto::UserInputBlock {
                items: vec![tau_proto::ContextItem::CompactionTrigger],
            },
        )],
    };
    let body = concat!(
        "data: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"private draft\"}]}}\n\n",
        "data: {\"type\":\"response.failed\",\"response\":{\"error\":{\"code\":\"incomplete_thinking\"},\"usage\":{\"input_tokens\":21,\"output_tokens\":7}}}\n\n"
    );
    let outcome = run_loopback_attempt(
        &prompt,
        &model,
        &format!(
            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        ),
    );
    let PromptAttemptOutcome::Terminal { finished, progress } = outcome else {
        panic!("must terminalize");
    };
    assert_eq!(
        finished.error_category,
        Some(tau_proto::ProviderErrorCategory::IncompleteThinking)
    );
    assert!(finished.output_items.is_empty() && progress.output_items.is_empty());
    assert_eq!(
        finished
            .usage
            .expect("observed usage")
            .response_received_tokens,
        7
    );
}

/// Only pre-output compact capacity failures authorize retreat. Ordinary
/// inference keeps its existing category even after accepted semantic output.
#[test]
fn local_summary_post_progress_capacity_error_revokes_recovery_authority() {
    let model: ResponsesModel =
        serde_json::from_value(serde_json::json!({"id": "test-model"})).expect("model");
    for compact in [false, true] {
        for progress in [false, true] {
            let mut prompt = crate::openai_tests::prompt();
            if compact {
                prompt.operation = tau_proto::PromptOperation::StandaloneCompaction;
                prompt.context = tau_proto::PromptContext {
                    blocks: vec![tau_proto::ContextBlock::UserInput(
                        tau_proto::UserInputBlock {
                            items: vec![tau_proto::ContextItem::CompactionTrigger],
                        },
                    )],
                };
            }
            let mut body = String::new();
            if progress {
                body.push_str("data: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"private draft\"}]}}\n\n");
            }
            body.push_str("data: {\"type\":\"response.failed\",\"response\":{\"error\":{\"code\":\"context_length_exceeded\"}}}\n\n");
            let outcome = run_loopback_attempt(
                &prompt,
                &model,
                &format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                ),
            );
            let PromptAttemptOutcome::Terminal {
                finished,
                progress: observed,
            } = outcome
            else {
                panic!("capacity error must terminalize");
            };
            assert_eq!(observed.has_timed_semantic_output, progress);
            assert_eq!(
                finished.failure_kind,
                Some(if compact && progress {
                    tau_proto::ProviderFailureKind::Unknown
                } else {
                    tau_proto::ProviderFailureKind::ContextWindowExceeded
                })
            );
            assert!(finished.output_items.is_empty());
        }
    }
}

/// Run the production public Responses adapter against one finite loopback
/// response.
fn run_loopback_attempt(
    prompt: &tau_proto::AgentPromptCreated,
    model: &ResponsesModel,
    response: &str,
) -> PromptAttemptOutcome {
    run_loopback_selected_attempt(prompt, model, None, response).0
}

/// Exercise the selected production native or generic adapter and capture its
/// actual finite wire body without contacting an external provider.
fn run_loopback_selected_attempt(
    prompt: &tau_proto::AgentPromptCreated,
    model: &ResponsesModel,
    grok: Option<&crate::GrokModel>,
    response: &str,
) -> (PromptAttemptOutcome, serde_json::Value) {
    run_loopback_selected_attempt_with_cancel(prompt, model, grok, response, &mut || false)
}

/// Drive the production loopback adapter with controlled cancellation reads.
fn run_loopback_selected_attempt_with_cancel(
    prompt: &tau_proto::AgentPromptCreated,
    model: &ResponsesModel,
    grok: Option<&crate::GrokModel>,
    response: &str,
    is_canceled: &mut impl FnMut() -> bool,
) -> (PromptAttemptOutcome, serde_json::Value) {
    run_loopback_route(
        prompt,
        model,
        grok.map_or(Route::Generic, Route::Grok),
        response,
        is_canceled,
    )
}

/// Exercise an exact provider policy over one finite loopback response.
fn run_loopback_route(
    prompt: &tau_proto::AgentPromptCreated,
    model: &ResponsesModel,
    route: Route<'_>,
    response: &str,
    is_canceled: &mut impl FnMut() -> bool,
) -> (PromptAttemptOutcome, serde_json::Value) {
    use path_std_io::Write as _;

    let listener = path_std_net::TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let address = listener.local_addr().expect("loopback address");
    let response = response.to_owned();
    let server = path_std_thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept request");
        stream
            .set_read_timeout(Some(LOOPBACK_SOCKET_TIMEOUT))
            .expect("bound loopback request read");
        stream
            .set_write_timeout(Some(LOOPBACK_SOCKET_TIMEOUT))
            .expect("bound loopback response write");
        let body =
            consume_loopback_request(&mut stream).expect("consume complete loopback request");
        stream
            .write_all(response.as_bytes())
            .expect("write response");
        serde_json::from_slice(&body).expect("JSON request")
    });
    let provider = ResponsesProvider {
        base_url: format!("http://{address}/v1"),
        ..ResponsesProvider::default()
    };
    let network = tau_provider::OutboundNetworkPolicy::from_environment(Default::default(), None);
    let mut bytes = Vec::new();
    let mut writer = tau_proto::PeerOutputWriter::new(&mut bytes);
    let outcome = run_selected_prompt_attempt(
        &prompt.agent_prompt_id,
        prompt,
        &provider,
        model,
        route,
        false,
        &mut writer,
        is_canceled,
        &network,
        tau_proto::ProviderAttempt::ONE,
    );
    (outcome, server.join().expect("loopback server"))
}

#[test]
fn chatgpt_plan_preserves_local_repetition_stop_without_retry() {
    let prompt = crate::openai_tests::prompt();
    let model: ResponsesModel =
        serde_json::from_value(serde_json::json!({"id":"test-model"})).expect("model");
    let added = serde_json::json!({"type":"response.output_item.added","output_index":0,"item":{"type":"message","role":"assistant","content":[]}});
    let delta = serde_json::json!({"type":"response.output_text.delta","output_index":0,"delta":"x".repeat(2048)});
    let body = format!("data: {added}\n\ndata: {delta}\n\n");
    let response = format!(
        "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    );
    let (outcome, _) =
        run_loopback_route(&prompt, &model, Route::ChatGptPlan, &response, &mut || {
            false
        });
    let PromptAttemptOutcome::Terminal { finished, .. } = outcome else {
        panic!("local repetition must terminate this attempt");
    };
    assert_eq!(
        finished.stop_reason,
        tau_proto::ProviderStopReason::RepetitionDetected
    );
    assert!(finished.output_items.is_empty());
}

/// A plan-sharing response must reach canonical completion; EOF, streamed
/// failures and incomplete output never authorize retry, fallback or success.
#[test]
fn chatgpt_plan_requires_completed_and_never_returns_inference_retry() {
    let prompt = crate::openai_tests::prompt();
    let model: ResponsesModel =
        serde_json::from_value(serde_json::json!({"id":"test-model"})).expect("model");
    for terminal in [
        "response.completed",
        "response.done",
        "response.incomplete",
        "response.failed",
        "eof",
        "done-sentinel",
    ] {
        let body = if terminal == "done-sentinel" {
            "data: [DONE]\n\n".to_owned()
        } else if terminal == "eof" {
            "data: {\"type\":\"response.created\",\"response\":{\"id\":\"r\"}}\n\n".to_owned()
        } else {
            format!(
                "data: {}\n\n",
                serde_json::json!({
                    "type":terminal,
                    "response":{"id":"r","output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"partial"}]}],
                        "incomplete_details":{"reason":"max_output_tokens"},
                        "error":{"code":"subscription_sharing_usage_limit_exceeded"}}
                })
            )
        };
        let response = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        );
        let (outcome, wire) =
            run_loopback_route(&prompt, &model, Route::ChatGptPlan, &response, &mut || {
                false
            });
        assert_eq!(wire["store"], false);
        assert!(wire.get("max_output_tokens").is_none());
        let finished = match outcome {
            PromptAttemptOutcome::Finished(finished)
            | PromptAttemptOutcome::Terminal { finished, .. } => finished,
            _ => panic!("{terminal} must finish exactly this attempt without retry"),
        };
        assert_eq!(
            finished.stop_reason == tau_proto::ProviderStopReason::EndTurn,
            terminal == "response.completed",
            "{terminal}"
        );
        if terminal != "response.completed" {
            assert_eq!(finished.stop_reason, tau_proto::ProviderStopReason::Error);
        }
    }
}

/// Consume the finite Content-Length request shape emitted by the loopback
/// adapter without treating an individual read as an HTTP message boundary.
fn consume_loopback_request(reader: &mut impl path_std_io::Read) -> path_std_io::Result<Vec<u8>> {
    let mut received = Vec::new();
    let header_end = loop {
        let mut chunk = [0_u8; 8192];
        let count = reader.read(&mut chunk)?;
        if count == 0 {
            return Err(path_std_io::Error::new(
                path_std_io::ErrorKind::UnexpectedEof,
                "loopback request ended before complete headers",
            ));
        }
        received.extend_from_slice(&chunk[..count]);
        if let Some(offset) = received.windows(4).position(|window| window == b"\r\n\r\n") {
            break offset + 4;
        }
        if received.len() > LOOPBACK_REQUEST_HEADER_LIMIT {
            return Err(path_std_io::Error::new(
                path_std_io::ErrorKind::InvalidData,
                "loopback request headers exceed fixture limit",
            ));
        }
    };
    if LOOPBACK_REQUEST_HEADER_LIMIT < header_end {
        return Err(path_std_io::Error::new(
            path_std_io::ErrorKind::InvalidData,
            "loopback request headers exceed fixture limit",
        ));
    }

    let headers = std::str::from_utf8(&received[..header_end]).map_err(|error| {
        path_std_io::Error::new(
            path_std_io::ErrorKind::InvalidData,
            format!("loopback request headers are not UTF-8: {error}"),
        )
    })?;
    let mut content_length = None;
    for line in headers.split("\r\n").skip(1) {
        if line.is_empty() {
            break;
        }
        let (name, value) = line.split_once(':').ok_or_else(|| {
            path_std_io::Error::new(
                path_std_io::ErrorKind::InvalidData,
                "loopback request contains a malformed header",
            )
        })?;
        if name.eq_ignore_ascii_case("transfer-encoding") {
            return Err(path_std_io::Error::new(
                path_std_io::ErrorKind::InvalidData,
                "loopback request fixture does not support Transfer-Encoding",
            ));
        }
        if name.eq_ignore_ascii_case("content-length") {
            if content_length.is_some() {
                return Err(path_std_io::Error::new(
                    path_std_io::ErrorKind::InvalidData,
                    "loopback request contains duplicate Content-Length",
                ));
            }
            content_length = Some(value.trim().parse::<usize>().map_err(|error| {
                path_std_io::Error::new(
                    path_std_io::ErrorKind::InvalidData,
                    format!("loopback request has invalid Content-Length: {error}"),
                )
            })?);
        }
    }
    let content_length = content_length.ok_or_else(|| {
        path_std_io::Error::new(
            path_std_io::ErrorKind::InvalidData,
            "loopback request is missing Content-Length",
        )
    })?;
    if LOOPBACK_REQUEST_BODY_LIMIT < content_length {
        return Err(path_std_io::Error::new(
            path_std_io::ErrorKind::InvalidData,
            "loopback request body exceeds fixture limit",
        ));
    }

    let buffered_body = received.len() - header_end;
    if content_length < buffered_body {
        return Err(path_std_io::Error::new(
            path_std_io::ErrorKind::InvalidData,
            "loopback request contains bytes after its declared body",
        ));
    }
    let mut remaining = content_length - buffered_body;
    while remaining != 0 {
        let mut chunk = [0_u8; 8192];
        let read_limit = remaining.min(chunk.len());
        let count = reader.read(&mut chunk[..read_limit])?;
        if count == 0 {
            return Err(path_std_io::Error::new(
                path_std_io::ErrorKind::UnexpectedEof,
                "loopback request ended before its declared body",
            ));
        }
        remaining -= count;
        received.extend_from_slice(&chunk[..count]);
    }
    Ok(received.split_off(header_end))
}

/// Native compaction submits a finite two-field request and installs only its
/// single opaque output, not an ordinary assistant narrative.
#[test]
fn grok_native_compact_dispatches_once_and_returns_opaque_item() {
    let mut prompt = crate::openai_tests::prompt();
    prompt.system_prompt = "native Grok instruction".into();
    prompt.operation = tau_proto::PromptOperation::StandaloneCompaction;
    prompt
        .context
        .blocks
        .push(tau_proto::ContextBlock::UserInput(
            tau_proto::UserInputBlock {
                items: vec![tau_proto::ContextItem::CompactionTrigger],
            },
        ));
    let model: ResponsesModel = serde_json::from_value(serde_json::json!({
        "id": "grok-4.7", "context_window": 500000
    }))
    .expect("model");
    let native: crate::GrokModel = serde_json::from_value(serde_json::json!({
        "id": "grok-4.7", "context_window": 500000, "function_tools": true
    }))
    .expect("native model");
    let body = r#"{"object":"response.compaction","id":"cmp_test","output":[{"type":"compaction","id":"cmp_test","encrypted_content":"sealed"}],"usage":{"input_tokens":120,"output_tokens":9}}"#;
    let response = format!(
        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    );
    let (outcome, wire) = run_loopback_selected_attempt(&prompt, &model, Some(&native), &response);
    let PromptAttemptOutcome::Finished(finished) = outcome else {
        panic!("native opaque compact must finish");
    };
    assert_eq!(finished.stop_reason, tau_proto::ProviderStopReason::EndTurn);
    assert!(matches!(
        finished.output_items.as_slice(),
        [tau_proto::ContextItem::Compaction(_)]
    ));
    assert_eq!(
        finished.usage.as_ref().expect("usage").prompt_sent_tokens,
        120
    );
    assert_eq!(
        finished
            .usage
            .as_ref()
            .expect("usage")
            .response_received_tokens,
        9
    );
    let input = wire["input"].as_array().expect("input");
    assert_eq!(input.first().expect("instruction")["role"], "system");
    assert_eq!(input[0]["content"], "native Grok instruction");
    assert_eq!(wire["model"], "grok-4.7");
    assert_eq!(wire.as_object().expect("object").len(), 2);
    assert_eq!(
        prompt.operation,
        tau_proto::PromptOperation::StandaloneCompaction
    );
}

/// An invalid or rejected native response must never trigger a second paid
/// summary request or install a partial compaction window.
#[test]
fn grok_native_compact_rejects_non_compaction_output_without_fallback() {
    let mut prompt = crate::openai_tests::prompt();
    prompt.operation = tau_proto::PromptOperation::StandaloneCompaction;
    prompt
        .context
        .blocks
        .push(tau_proto::ContextBlock::UserInput(
            tau_proto::UserInputBlock {
                items: vec![tau_proto::ContextItem::CompactionTrigger],
            },
        ));
    let model: ResponsesModel = serde_json::from_value(serde_json::json!({
        "id": "grok-4.7", "context_window": 500000
    }))
    .expect("model");
    let native: crate::GrokModel = serde_json::from_value(serde_json::json!({
        "id": "grok-4.7", "context_window": 500000
    }))
    .expect("native");
    let body = r#"{"object":"response.compaction","id":"cmp_bad","output":[{"type":"message","role":"assistant"}],"usage":{"input_tokens":120,"output_tokens":9}}"#;
    let response = format!(
        "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    );
    let (outcome, _) = run_loopback_selected_attempt(&prompt, &model, Some(&native), &response);
    let PromptAttemptOutcome::Terminal { finished, .. } = outcome else {
        panic!("invalid replacement must be terminal");
    };
    assert!(finished.output_items.is_empty());
    assert_eq!(
        finished.failure_kind,
        Some(tau_proto::ProviderFailureKind::RequestRejected)
    );
    assert_eq!(
        finished
            .usage
            .expect("rejected usage")
            .response_received_tokens,
        9
    );
    assert_eq!(finished.provider_response_id.as_deref(), Some("cmp_bad"));
    let rejected = "HTTP/1.1 403 Forbidden\r\ncontent-length: 0\r\nconnection: close\r\n\r\n";
    let (outcome, _) = run_loopback_selected_attempt(&prompt, &model, Some(&native), rejected);
    assert!(matches!(outcome, PromptAttemptOutcome::Terminal { .. }));
    // Raw body bytes never pass the unary parser before complete receipt.
    // Reqwest reports incomplete bodies as decoding failures. Preserve that
    // conservative category rather than guessing from the raw bytes.
    let ambiguous = "HTTP/1.1 200 OK\r\ncontent-length: 1000\r\nconnection: close\r\n\r\n{}";
    let (outcome, _) = run_loopback_selected_attempt(&prompt, &model, Some(&native), ambiguous);
    assert!(matches!(outcome, PromptAttemptOutcome::Terminal { .. }));
}

/// Typed request transport reaches the shared bounded scheduler. Decoding and
/// unknown-status failures remain terminal even with complete-looking raw JSON.
#[test]
fn grok_native_compact_transport_preserves_pre_output_retry_evidence() {
    let mut prompt = crate::openai_tests::prompt();
    prompt.operation = tau_proto::PromptOperation::StandaloneCompaction;
    prompt
        .context
        .blocks
        .push(tau_proto::ContextBlock::UserInput(
            tau_proto::UserInputBlock {
                items: vec![tau_proto::ContextItem::CompactionTrigger],
            },
        ));
    let model: ResponsesModel =
        serde_json::from_value(serde_json::json!({"id":"grok-4.7","context_window":500000}))
            .expect("model");
    let native: crate::GrokModel =
        serde_json::from_value(serde_json::json!({"id":"grok-4.7","context_window":500000}))
            .expect("native");
    let body = r#"{"object":"response.compaction","id":"cmp_1","output":[{"type":"compaction","id":"cmp_1","encrypted_content":"sealed"}]}"#;
    let (outcome, _) = run_loopback_selected_attempt(&prompt, &model, Some(&native), "");
    assert!(matches!(outcome, PromptAttemptOutcome::Retry {
        decision, progress, backend_reached: true, ..
    } if decision.class == tau_provider::retry_policy::RetryClass::Transport
        && !progress.has_timed_semantic_output && progress.output_items.is_empty()));
    let incomplete = format!(
        "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len() + 1
    );
    let (outcome, _) = run_loopback_selected_attempt(&prompt, &model, Some(&native), &incomplete);
    assert!(
        matches!(outcome, PromptAttemptOutcome::Terminal { .. }),
        "decoding failure stays conservative even with complete-looking raw JSON"
    );
    let rejected =
        "HTTP/1.1 503 Service Unavailable\r\ncontent-length: 1000\r\nconnection: close\r\n\r\n{}";
    let (outcome, _) = run_loopback_selected_attempt(&prompt, &model, Some(&native), rejected);
    assert!(
        matches!(outcome, PromptAttemptOutcome::Terminal { .. }),
        "known status rejection must not turn into a transport retry when its body breaks"
    );
}

/// Cancellation during lowering is not evidence of dispatch.
#[test]
fn grok_native_compact_pre_dispatch_cancel_has_no_backend() {
    let mut prompt = crate::openai_tests::prompt();
    prompt.operation = tau_proto::PromptOperation::StandaloneCompaction;
    prompt
        .context
        .blocks
        .push(tau_proto::ContextBlock::UserInput(
            tau_proto::UserInputBlock {
                items: vec![tau_proto::ContextItem::CompactionTrigger],
            },
        ));
    let model: ResponsesModel = serde_json::from_value(serde_json::json!({
        "id": "grok-4.7", "context_window": 500000
    }))
    .expect("model");
    let native: crate::GrokModel = serde_json::from_value(serde_json::json!({
        "id": "grok-4.7", "context_window": 500000
    }))
    .expect("native");
    let outcome = run_selected_prompt_attempt(
        &prompt.agent_prompt_id,
        &prompt,
        &ResponsesProvider {
            base_url: "http://127.0.0.1:0/v1".into(),
            ..Default::default()
        },
        &model,
        Route::Grok(&native),
        false,
        &mut tau_proto::PeerOutputWriter::new(Vec::new()),
        &mut || true,
        &tau_provider::OutboundNetworkPolicy::from_environment(Default::default(), None),
        tau_proto::ProviderAttempt::ONE,
    );
    assert!(matches!(
        outcome,
        PromptAttemptOutcome::Canceled {
            backend_reached: false,
            ..
        }
    ));
}

/// Cancellation just after a complete native reply must not turn the paid
/// attempt into a failure eligible for a second dispatch or commit its output.
#[test]
fn grok_native_compact_late_cancel_discards_opaque_output() {
    let mut prompt = crate::openai_tests::prompt();
    prompt.operation = tau_proto::PromptOperation::StandaloneCompaction;
    prompt
        .context
        .blocks
        .push(tau_proto::ContextBlock::UserInput(
            tau_proto::UserInputBlock {
                items: vec![tau_proto::ContextItem::CompactionTrigger],
            },
        ));
    let model: ResponsesModel = serde_json::from_value(serde_json::json!({
        "id": "grok-4.7", "context_window": 500000
    }))
    .expect("model");
    let native: crate::GrokModel = serde_json::from_value(serde_json::json!({
        "id": "grok-4.7", "context_window": 500000
    }))
    .expect("native");
    let body = r#"{"object":"response.compaction","id":"cmp_late","output":[{"type":"compaction","id":"cmp_late","encrypted_content":"sealed"}]}"#;
    let response = format!(
        "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    );
    let mut checks = 0;
    let (outcome, _) = run_loopback_selected_attempt_with_cancel(
        &prompt,
        &model,
        Some(&native),
        &response,
        &mut || {
            checks += 1;
            2 <= checks
        },
    );
    assert!(matches!(outcome, PromptAttemptOutcome::Canceled { .. }));
}

/// Scripted reads make request fragmentation deterministic rather than relying
/// on the kernel to preserve separate socket writes.
struct ScriptedRead {
    /// Chunks returned by successive reads.
    chunks: std::collections::VecDeque<Vec<u8>>,
}

impl path_std_io::Read for ScriptedRead {
    fn read(&mut self, buffer: &mut [u8]) -> path_std_io::Result<usize> {
        let Some(mut chunk) = self.chunks.pop_front() else {
            return Ok(0);
        };
        let count = chunk.len().min(buffer.len());
        buffer[..count].copy_from_slice(&chunk[..count]);
        if count != chunk.len() {
            chunk.drain(..count);
            self.chunks.push_front(chunk);
        }
        Ok(count)
    }
}

/// The fixture reader must preserve body bytes buffered with fragmented headers
/// and continue until the declared body is complete.
#[test]
fn loopback_request_reader_handles_fragmented_headers_and_buffered_body() {
    let mut reader = ScriptedRead {
        chunks: [
            b"POST /v1/responses HTTP/1.1\r\ncontent-len".to_vec(),
            b"gth: 11\r\nx-test: value\r\n\r".to_vec(),
            b"\nhello ".to_vec(),
            b"world".to_vec(),
        ]
        .into(),
    };

    consume_loopback_request(&mut reader).expect("consume fragmented request");
    assert!(reader.chunks.is_empty());
}

/// A request body larger than the former single-read buffer must be consumed
/// completely before the fixture writes its response.
#[test]
fn loopback_request_reader_consumes_large_body_exactly() {
    let body = vec![b'x'; 16 * 1024];
    let mut request = format!(
        "POST /v1/responses HTTP/1.1\r\nContent-Length: {}\r\n\r\n",
        body.len()
    )
    .into_bytes();
    request.extend_from_slice(&body);
    let request_len = request.len();
    request.extend_from_slice(b"sentinel");
    let mut reader = path_std_io::Cursor::new(request);

    consume_loopback_request(&mut reader).expect("consume large request");
    assert_eq!(reader.position(), request_len as u64);
}

/// Premature body EOF must fail clearly rather than allowing the fixture to
/// reply to a partially delivered request.
#[test]
fn loopback_request_reader_rejects_premature_body_eof() {
    let mut reader =
        path_std_io::Cursor::new(b"POST / HTTP/1.1\r\nContent-Length: 5\r\n\r\nabc".as_slice());

    let error = consume_loopback_request(&mut reader).expect_err("reject truncated request");
    assert_eq!(error.kind(), path_std_io::ErrorKind::UnexpectedEof);
    assert!(error.to_string().contains("declared body"));
}

/// Unsupported transfer framing must fail explicitly instead of being treated
/// as an empty or complete request.
#[test]
fn loopback_request_reader_rejects_transfer_encoding() {
    let mut reader = path_std_io::Cursor::new(
        b"POST / HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n".as_slice(),
    );

    let error = consume_loopback_request(&mut reader).expect_err("reject chunked request");
    assert_eq!(error.kind(), path_std_io::ErrorKind::InvalidData);
    assert!(error.to_string().contains("Transfer-Encoding"));
}

/// Oversized declarations must fail before the fixture waits for or allocates
/// the declared request body.
#[test]
fn loopback_request_reader_rejects_body_over_fixture_limit() {
    let request = format!(
        "POST / HTTP/1.1\r\nContent-Length: {}\r\n\r\n",
        LOOPBACK_REQUEST_BODY_LIMIT + 1
    );
    let mut reader = path_std_io::Cursor::new(request);

    let error = consume_loopback_request(&mut reader).expect_err("reject oversized body");
    assert_eq!(error.kind(), path_std_io::ErrorKind::InvalidData);
    assert!(error.to_string().contains("body exceeds fixture limit"));
}

/// Headers that never terminate within the fixture cap must fail rather than
/// allowing an indefinitely growing request buffer.
#[test]
fn loopback_request_reader_rejects_headers_over_fixture_limit() {
    let mut reader = path_std_io::Cursor::new(vec![b'x'; LOOPBACK_REQUEST_HEADER_LIMIT + 8192]);

    let error = consume_loopback_request(&mut reader).expect_err("reject oversized headers");
    assert_eq!(error.kind(), path_std_io::ErrorKind::InvalidData);
    assert!(error.to_string().contains("headers exceed fixture limit"));
}

/// A successful retried public Responses attempt retains the scheduler's
/// logical attempt ordinal in the terminal report.
#[test]
fn retried_attempt_retains_provider_attempt() {
    let prompt = crate::openai_tests::prompt();
    let provider = ResponsesProvider {
        base_url: "https://api.openai.com/v1".to_owned(),
        ..ResponsesProvider::default()
    };
    let attempt = tau_proto::ProviderAttempt::new(3).expect("provider attempt");
    let response = finished(
        &prompt.agent_prompt_id,
        &prompt,
        &provider,
        Vec::new(),
        tau_proto::ProviderStopReason::EndTurn,
        None,
        None,
        None,
        None,
        true,
        attempt,
    );
    assert_eq!(response.provider_attempt, attempt);
}

/// Generic Responses local summaries expose byte/timing progress without
/// exposing assistant or reasoning output before terminal validation.
#[test]
fn standalone_summary_progress_is_stats_only() {
    let mut prompt = crate::openai_tests::prompt();
    prompt.operation = tau_proto::PromptOperation::StandaloneCompaction;
    let mut sampler = ResponsesResponseSampler::new();
    let progress = FakeSamplingProgress {
        bytes: 42,
        nonsemantic: false,
        message: "private narrative",
        reasoning: "private reasoning",
        on_visit: Some(&|| panic!("standalone compaction must not visit display output")),
    };
    let mut bytes = Vec::new();
    let mut writer = tau_proto::PeerOutputWriter::new(&mut bytes);
    sampler.emit_if_due_from(&prompt.agent_prompt_id, &prompt, &progress, &mut writer);
    sampler.flush_from(
        &prompt.agent_prompt_id,
        &prompt,
        &FakeSamplingProgress {
            bytes: 84,
            ..progress
        },
        &mut writer,
    );

    let updates = read_sampled_updates(&bytes);
    assert_eq!(updates.len(), 2);
    for (update, (previous, current)) in updates.iter().zip([(0, 42), (42, 84)]) {
        assert!(update.deltas.is_empty());
        let stats = update.response_stats.as_ref().expect("content-free stats");
        assert_eq!(stats.previous.response_bytes_received, previous);
        assert_eq!(stats.current.response_bytes_received, current);
    }
}

/// Public Responses excludes arbitrary local lowering time and includes only
/// post-send semantic latency for both ordinary and standalone sampling.
#[test]
fn dispatch_reanchors_semantic_timing_without_changing_update_schema() {
    let attempt_started = path_std_time::Instant::now();
    let dispatched_at = attempt_started + path_std_time::Duration::from_secs(91);
    let initial_at = dispatched_at + path_std_time::Duration::from_millis(5);
    let semantic_at = dispatched_at + path_std_time::Duration::from_millis(17);
    let terminal_at = dispatched_at + path_std_time::Duration::from_millis(23);

    for operation in [
        tau_proto::PromptOperation::Inference,
        tau_proto::PromptOperation::StandaloneCompaction,
    ] {
        let mut prompt = crate::openai_tests::prompt();
        prompt.operation = operation;
        let mut sampler = ResponsesResponseSampler::new_at(attempt_started);
        sampler.mark_dispatched(dispatched_at);

        let mut bytes = Vec::new();
        let mut writer = tau_proto::PeerOutputWriter::new(&mut bytes);
        sampler.emit_from_at(
            &prompt.agent_prompt_id,
            &prompt,
            &FakeSamplingProgress {
                bytes: 1,
                nonsemantic: true,
                ..Default::default()
            },
            &mut writer,
            initial_at,
            false,
        );
        sampler.emit_from_at(
            &prompt.agent_prompt_id,
            &prompt,
            &FakeSamplingProgress {
                bytes: 2,
                message: "a",
                on_visit: Some(&|| {
                    panic!("cadence-suppressed progress must not visit display output")
                }),
                ..Default::default()
            },
            &mut writer,
            semantic_at,
            false,
        );
        sampler.emit_from_at(
            &prompt.agent_prompt_id,
            &prompt,
            &FakeSamplingProgress {
                bytes: 3,
                message: "ab",
                ..Default::default()
            },
            &mut writer,
            terminal_at,
            true,
        );

        let updates = read_sampled_updates(&bytes);
        assert_eq!(updates.len(), 2);
        let initial = updates[0].response_stats.as_ref().expect("initial stats");
        assert_eq!(initial.current.elapsed_micros, 5_000);
        assert_eq!(initial.first_semantic_output_elapsed_micros, None);
        let terminal = updates[1].response_stats.as_ref().expect("terminal stats");
        assert_eq!(terminal.previous, initial.current);
        assert_eq!(terminal.current.elapsed_micros, 23_000);
        assert_eq!(terminal.first_semantic_output_elapsed_micros, Some(17_000));
    }
}

fn summary_config() -> SummaryCompactionConfig {
    SummaryCompactionConfig::new(
        NonZeroU64::new(128_000).expect("positive"),
        NonZeroU32::new(4_096).expect("positive"),
        NonZeroU64::new(8_192).expect("positive"),
    )
    .expect("valid explicit summary profile")
}

/// Public Responses must share the generic fallback and fieldwise override
/// semantics without publishing a proactive threshold.
#[test]
fn local_summary_compaction_uses_generic_defaults_and_partial_overrides() {
    let provider: ResponsesProvider = serde_json::from_value(serde_json::json!({
        "models": [
            {"id": "default", "context_window": 8192},
            {
                "id": "partial",
                "context_window": 8192,
                "local_summary_compaction": {"max_output_tokens": 2048}
            }
        ]
    }))
    .expect("Responses models");
    provider
        .validate_local_summary_compaction()
        .expect("valid partial override");

    let published = models_for_provider(&tau_proto::ProviderName::new("responses"), &provider);
    assert!(
        published
            .iter()
            .all(|model| model.supports_standalone_compaction)
    );
    assert!(
        published
            .iter()
            .all(|model| model.standalone_compaction_threshold.is_none())
    );

    let defaults = resolved_summary_config(&provider.models[0]).expect("generic fallback");
    assert_eq!(defaults.max_output_tokens(), None);
    let partial = resolved_summary_config(&provider.models[1]).expect("partial override");
    assert_eq!(partial.max_output_tokens(), Some(2048));
    assert_eq!(
        partial.max_output_bytes(),
        tau_proto::LOCAL_COMPACTION_NARRATIVE_MAX_BYTES as u64
    );
}

/// Public Responses cache modes have distinct serializable variants, so direct
/// Rust construction cannot attach a boundary to implicit mode or omit one from
/// explicit mode.
#[test]
fn public_cache_options_are_structurally_mode_tagged() {
    let options = [
        (
            OpenAiPromptCacheOptions::Implicit {
                ttl: OpenAiPromptCacheTtl::Minutes30,
            },
            serde_json::json!({"mode": "implicit", "ttl": "30m"}),
        ),
        (
            OpenAiPromptCacheOptions::Explicit {
                ttl: OpenAiPromptCacheTtl::Minutes30,
                boundary: OpenAiPromptCacheBoundary::FirstInputText,
            },
            serde_json::json!({
                "mode": "explicit",
                "ttl": "30m",
                "boundary": "first_input_text"
            }),
        ),
    ];
    for (options, wire) in options {
        assert_eq!(
            serde_json::to_value(options).expect("serialize valid cache options"),
            wire
        );
        assert_eq!(
            serde_json::from_value::<OpenAiPromptCacheOptions>(wire)
                .expect("deserialize valid cache options"),
            options
        );
    }
}

/// Public Responses accepts implicit caching without a marker, requires its
/// explicit boundary, and rejects retired or nonsensical cache controls.
#[test]
fn profile_validates_independent_cache_mode_lifetime_and_boundary() {
    let implicit: ResponsesProvider = serde_json::from_value(serde_json::json!({
        "compat": {
            "openai_prompt_cache": {
                "key": "agent",
                "options": {
                    "mode": "implicit",
                    "ttl": "30m"
                }
            }
        }
    }))
    .expect("implicit cache profile");
    assert_eq!(
        implicit.compat.openai_prompt_cache,
        Some(OpenAiPromptCache {
            key: crate::OpenAiPromptCacheKey::Agent,
            options: OpenAiPromptCacheOptions::Implicit {
                ttl: OpenAiPromptCacheTtl::Minutes30,
            },
        })
    );

    let explicit: ResponsesProvider = serde_json::from_value(serde_json::json!({
        "compat": {
            "openai_prompt_cache": {
                "key": "agent",
                "options": {
                    "mode": "explicit",
                    "ttl": "30m",
                    "boundary": "first_input_text"
                }
            }
        }
    }))
    .expect("explicit cache profile");
    assert!(matches!(
        explicit.compat.openai_prompt_cache,
        Some(OpenAiPromptCache {
            options: OpenAiPromptCacheOptions::Explicit {
                ttl: OpenAiPromptCacheTtl::Minutes30,
                boundary: OpenAiPromptCacheBoundary::FirstInputText,
            },
            ..
        })
    ));

    let invalid = [
        (
            serde_json::json!({"key": "agent"}),
            "openai_prompt_cache requires `options`",
        ),
        (
            serde_json::json!({"key": "agent", "retention": "24h"}),
            "openai_prompt_cache.retention is retired",
        ),
        (
            serde_json::json!({"key": "agent", "retention": null}),
            "openai_prompt_cache.retention is retired",
        ),
        (
            serde_json::json!({"key": "agent", "options": {
                "mode": "implicit", "ttl": "30m", "boundary": "first_input_text"
            }}),
            "boundary requires `mode: explicit`",
        ),
        (
            serde_json::json!({"key": "agent", "options": {
                "mode": "explicit", "ttl": "30m"
            }}),
            "mode `explicit` requires `boundary`",
        ),
        (
            serde_json::json!({"key": "agent", "options": {
                "mode": "explicit", "ttl": "30m", "boundary": "system_prompt"
            }}),
            "unknown variant `system_prompt`",
        ),
    ];
    for (cache, expected) in invalid {
        let error = serde_json::from_value::<ResponsesProvider>(serde_json::json!({
            "compat": {"openai_prompt_cache": cache}
        }))
        .expect_err("invalid cache configuration");
        assert!(
            error.to_string().contains(expected),
            "cache validation must report `{expected}`: {error}"
        );
    }
}

/// Hydrated Responses provider serialization must retain its explicit route and
/// model list rather than gaining discovery or an implicit model; this does not
/// cover credential-free persisted settings.
#[test]
fn profile_round_trips_explicit_models() {
    let profile: ResponsesProvider = serde_json::from_value(serde_json::json!({
        "base_url": "https://example.test/v1",
        "api_key": "fixture-api-key",
        "models": [{"id": "example-model"}]
    }))
    .expect("profile");
    let encoded = serde_json::to_value(&profile).expect("serialize profile");
    assert_eq!(encoded["base_url"], "https://example.test/v1");
    assert_eq!(encoded["models"][0]["id"], "example-model");
    assert!(encoded["models"][0].get("reasoning_effort").is_none());
    assert!(encoded.get("protocol_preset").is_none());
    assert_eq!(encoded["transport"], "sse");
}

/// Profiles written before transport selection must remain SSE, while explicit
/// WebSocket selection must round-trip using the public configuration spelling.
#[test]
fn profile_transport_defaults_and_round_trips() {
    let legacy: ResponsesProvider =
        serde_json::from_value(serde_json::json!({})).expect("legacy profile");
    assert_eq!(legacy.transport, tau_provider_responses::Transport::Sse);
    let websocket: ResponsesProvider = serde_json::from_value(serde_json::json!({
        "transport": "websocket"
    }))
    .expect("WebSocket profile");
    assert_eq!(
        websocket.transport,
        tau_provider_responses::Transport::Websocket
    );
    assert_eq!(
        serde_json::to_value(websocket).expect("serialize")["transport"],
        "websocket"
    );
}

/// Final provider metadata must report the selected public Responses transport
/// rather than retaining the historical unconditional HTTP/SSE label.
#[test]
fn backend_metadata_matches_profile_transport() {
    let mut provider = ResponsesProvider::default();
    assert_eq!(
        backend_transport(&provider),
        tau_proto::ProviderBackendTransport::HttpSse
    );
    provider.transport = tau_provider_responses::Transport::Websocket;
    assert_eq!(
        backend_transport(&provider),
        tau_proto::ProviderBackendTransport::Websocket
    );
}

/// An omitted model effort override must retain the complete canonical public
/// Responses capability set, so existing profiles gain the documented default.
#[test]
fn profile_publishes_default_responses_efforts() {
    let provider = ResponsesProvider {
        standalone_tool_outputs: false,
        cache_diagnostics: Default::default(),
        base_url: "https://example.test/v1".to_owned(),
        api_key: String::new(),
        models: vec![ResponsesModel {
            id: tau_proto::ModelName::new("example-model"),
            reasoning_effort: None,
            compat: None,
            display_name: None,
            context_window: tau_proto::TokenCount::new(128_000),
            max_input_tokens: None,
            max_output_tokens: None,
            tags: Vec::new(),
            supports_parallel_tool_calls: true,
            local_summary_compaction: None,
            cache_contract: None,
            est_uncached_input_cost_1m_usd: None,
            est_cached_input_cost_1m_usd: None,
            est_cache_write_input_cost_1m_usd: None,
            est_output_cost_1m_usd: None,
            est_cache_storage_cost_1m_token_hour_usd: None,
        }],
        tags: Vec::new(),
        max_output_tokens: 0,
        transport: tau_provider_responses::Transport::Sse,
        compat: ResponsesCompat::default(),
    };
    let models = models_for_provider(&tau_proto::ProviderName::new("responses"), &provider);
    assert_eq!(models.len(), 1);
    assert_eq!(models[0].id.to_string(), "responses/example-model");
    assert_eq!(
        models[0].supported_tool_types,
        vec![tau_proto::ToolType::Function]
    );
    assert_eq!(
        models[0].efforts,
        tau_proto::ReasoningEffortCapability::mapped([
            tau_proto::NativeReasoningEffort::None,
            tau_proto::NativeReasoningEffort::Minimal,
            tau_proto::NativeReasoningEffort::Low,
            tau_proto::NativeReasoningEffort::Medium,
            tau_proto::NativeReasoningEffort::High,
            tau_proto::NativeReasoningEffort::XHigh,
            tau_proto::NativeReasoningEffort::Max,
        ])
    );
    assert!(!models[0].supports_compaction);
    assert!(models[0].supports_standalone_compaction);
    assert_eq!(models[0].standalone_compaction_threshold, None);
}

/// Startup profile selection is closed and defaults to scalar metadata without
/// changing the separate durable-session exact capture policy.
#[test]
fn responses_cache_diagnostics_profile_defaults_on_and_accepts_only_closed_modes() {
    use tau_provider::cache_diagnostic::CacheDiagnostics;
    let default: ResponsesProvider = serde_json::from_str("{}").expect("default profile");
    assert_eq!(default.cache_diagnostics, CacheDiagnostics::Metadata);
    assert!(
        serde_json::to_value(default)
            .expect("serialize profile")
            .get("cache_diagnostics")
            .is_none()
    );
    let off: ResponsesProvider =
        serde_json::from_str(r#"{"cache_diagnostics":"off"}"#).expect("metadata opt-out");
    assert_eq!(off.cache_diagnostics, CacheDiagnostics::Off);
    assert!(serde_json::from_str::<ResponsesProvider>(r#"{"cache_diagnostics":"raw"}"#).is_err());
    assert!(serde_json::from_str::<ResponsesProvider>(r#"{"cache_diagnostics":false}"#).is_err());
}

/// Context-window token typing must retain the Responses profile bytes, zero
/// and default behavior, published metadata, and scalar summary-backend
/// derivation.
#[test]
fn context_window_token_count_preserves_profile_and_summary_behavior() {
    let configured: ResponsesModel =
        serde_json::from_str(r#"{"id":"local","context_window":8192}"#).expect("configured model");
    assert_eq!(configured.context_window, tau_proto::TokenCount::new(8192));
    assert_eq!(
        serde_json::to_string(&configured).expect("configured model JSON"),
        r#"{"id":"local","context_window":8192}"#
    );
    assert_eq!(
        models_for_provider(
            &ProviderName::new("local"),
            &ResponsesProvider {
                models: vec![configured],
                ..ResponsesProvider::default()
            },
        )[0]
        .context_window,
        tau_proto::TokenCount::new(8192)
    );
    assert_eq!(
        resolved_summary_config(&ResponsesModel {
            id: ModelName::new("local"),
            reasoning_effort: None,
            compat: None,
            display_name: None,
            context_window: tau_proto::TokenCount::new(8192),
            max_input_tokens: None,
            max_output_tokens: None,
            tags: Vec::new(),
            supports_parallel_tool_calls: true,
            local_summary_compaction: None,
            cache_contract: None,
            est_uncached_input_cost_1m_usd: None,
            est_cached_input_cost_1m_usd: None,
            est_cache_write_input_cost_1m_usd: None,
            est_output_cost_1m_usd: None,
            est_cache_storage_cost_1m_token_hour_usd: None,
        })
        .expect("positive context window")
        .max_output_tokens(),
        None
    );

    let defaulted: ResponsesModel =
        serde_json::from_str(r#"{"id":"defaulted"}"#).expect("defaulted model");
    assert_eq!(
        defaulted.context_window,
        tau_proto::TokenCount::new(128_000)
    );
    let zero: ResponsesModel =
        serde_json::from_str(r#"{"id":"zero","context_window":0}"#).expect("zero model");
    assert_eq!(zero.context_window, tau_proto::TokenCount::ZERO);
    assert!(
        resolved_summary_config(&zero).is_none(),
        "zero retains the prior disabled generic summary fallback"
    );
}

/// Public Responses profiles keep total, legal-input, model-output, and
/// provider policy limits distinct while legacy profiles retain old defaults.
#[test]
fn model_token_limits_are_independent_from_provider_output_policy() {
    let zero = serde_json::from_str::<ResponsesModel>(
        r#"{"id":"zero","context_window":8192,"max_output_tokens":0}"#,
    )
    .expect_err("zero output capability must not collide with omit-policy sentinel");
    assert!(zero.to_string().contains("nonzero"));
    let model: ResponsesModel = serde_json::from_str(
        r#"{"id":"wide","context_window":1050000,"max_input_tokens":922000,"max_output_tokens":128000}"#,
    )
    .expect("configured model limits");
    assert_eq!(model.requested_output_tokens(200_000), 128_000);
    assert_eq!(model.requested_output_tokens(8_192), 8_192);
    assert_eq!(model.requested_output_tokens(0), 0);
    let published = models_for_provider(
        &ProviderName::new("responses"),
        &ResponsesProvider {
            models: vec![model],
            max_output_tokens: 200_000,
            ..ResponsesProvider::default()
        },
    );
    assert_eq!(
        published[0].context_window,
        tau_proto::TokenCount::new(1_050_000)
    );
    assert_eq!(
        published[0].max_input_tokens,
        Some(tau_proto::TokenCount::new(922_000))
    );
    assert_eq!(
        published[0].max_output_tokens,
        Some(tau_proto::TokenCount::new(128_000))
    );
    assert_eq!(
        published[0].input_token_limit(),
        tau_proto::TokenCount::new(922_000)
    );
    let summary_limited: ResponsesModel =
        serde_json::from_str(r#"{"id":"summary","context_window":8192,"max_output_tokens":64}"#)
            .expect("summary-limited model");
    assert_eq!(
        resolved_summary_config(&summary_limited)
            .expect("summary support")
            .max_output_tokens(),
        None
    );
}

/// Public Responses emits both visible reasoning text and an opaque replay
/// item; summary validation must discard both while retaining one narrative.
#[test]
fn summary_validation_accepts_responses_dual_reasoning_representation() {
    let items = vec![
        tau_proto::ContextItem::ReasoningText(tau_proto::ReasoningTextItem {
            kind: tau_proto::ReasoningTextKind::Full,
            text: "bounded thought".to_owned(),
        }),
        tau_proto::ContextItem::Reasoning(
            tau_proto::OpaqueProviderItem::from_raw_json(
                r#"{"type":"reasoning","id":"reasoning-1"}"#,
            )
            .expect("valid reasoning item"),
        ),
        tau_proto::ContextItem::Message(tau_proto::MessageItem {
            provider_content: Vec::new(),
            role: tau_proto::ContextRole::Assistant,
            content: vec![tau_proto::ContentPart::Text {
                text: "useful checkpoint".to_owned(),
            }],
            phase: None,
            responses_raw_json: None,
        }),
    ];
    let config = summary_config();
    assert!(matches!(
        validate_responses_narrative_output(items, config),
        Ok(tau_proto::ContextItem::LocalCompactionNarrative(_))
    ));
}

/// Public Responses shares the narrow empty-summary category without granting
/// recovery to malformed or tool-shaped output.
#[test]
fn public_responses_empty_summary_preserves_recovery_classification() {
    let items = vec![tau_proto::ContextItem::ReasoningText(
        tau_proto::ReasoningTextItem {
            kind: tau_proto::ReasoningTextKind::Full,
            text: "bounded private thought".to_owned(),
        },
    )];
    assert_eq!(
        validate_responses_narrative_output(items, summary_config())
            .expect_err("missing narrative")
            .failure_kind(),
        tau_proto::ProviderFailureKind::LocalSummaryUnusable
    );
    assert_eq!(
        validate_responses_narrative_output(
            vec![tau_proto::ContextItem::CompactionTrigger],
            summary_config()
        )
        .expect_err("invalid shape")
        .failure_kind(),
        tau_proto::ProviderFailureKind::RequestRejected
    );
}

/// A clean zero-output backend completion must reach summary recovery rather
/// than the ordinary empty-inference guard; neither path returns a narrative.
#[test]
fn clean_empty_summary_reaches_extension_policy() {
    for compact in [false, true] {
        let outcome = run_summary_terminal_fixture(
            compact,
            "",
            r#"{"type":"response.completed","response":{"id":"empty","output":[]}}"#,
        );
        let PromptAttemptOutcome::Terminal { finished, .. } = outcome else {
            panic!("empty response must terminalize");
        };
        assert!(finished.output_items.is_empty());
        if compact {
            assert_eq!(finished.stop_reason, tau_proto::ProviderStopReason::Error);
            assert_eq!(
                finished.failure_kind,
                Some(tau_proto::ProviderFailureKind::LocalSummaryUnusable)
            );
            assert_eq!(finished.provider_response_id.as_deref(), Some("empty"));
        } else {
            assert_ne!(
                finished.failure_kind,
                Some(tau_proto::ProviderFailureKind::LocalSummaryUnusable)
            );
        }
    }
}

/// Terminal replacement may reconcile ordinary output, but must not erase a
/// recognized tool attempt's compact-only rejection. Unknown additions remain
/// compatible with both modes.
#[test]
fn summary_rejects_function_call_erased_by_terminal_replacement() {
    for compact in [false, true] {
        for item_type in ["function_call", "future_unknown_item"] {
            let prefix = format!(
                "data: {{\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{{\"type\":\"{item_type}\",\"call_id\":\"c1\",\"name\":\"noop\",\"arguments\":\"\"}}}}\n\n"
            );
            let outcome = run_summary_terminal_fixture(
                compact,
                &prefix,
                r#"{"type":"response.completed","response":{"id":"final","output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"checkpoint"}]}]}}"#,
            );
            if compact && item_type == "function_call" {
                let PromptAttemptOutcome::Terminal { finished, .. } = outcome else {
                    panic!("observed tool must reject summary");
                };
                assert!(finished.error.is_some());
                assert_eq!(
                    finished.failure_kind,
                    Some(tau_proto::ProviderFailureKind::RequestRejected)
                );
                assert!(finished.output_items.is_empty());
            } else {
                let PromptAttemptOutcome::Finished(finished) = outcome else {
                    panic!("ordinary replacement and unknown additions remain accepted");
                };
                assert_eq!(finished.stop_reason, tau_proto::ProviderStopReason::EndTurn);
                assert_eq!(finished.output_items.len(), 1);
                if compact {
                    assert!(matches!(
                        &finished.output_items[0],
                        tau_proto::ContextItem::LocalCompactionNarrative(item)
                            if item.narrative == "checkpoint"
                    ));
                }
            }
        }
    }
}

/// Original known refusal parts must reject summaries even if final projection
/// erases them; ordinary reconciliation and unknown additions stay compatible.
#[test]
fn summary_rejects_refusal_part_erased_by_terminal_replacement() {
    for compact in [false, true] {
        for event_type in ["response.content_part.added", "response.content_part.done"] {
            for part_type in ["refusal", "future_unknown_part"] {
                let prefix = format!(
                    "data: {{\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{{\"type\":\"message\",\"id\":\"m1\",\"role\":\"assistant\",\"content\":[]}}}}\n\n\
                     data: {{\"type\":\"{event_type}\",\"item_id\":\"m1\",\"output_index\":0,\"content_index\":0,\"part\":{{\"type\":\"{part_type}\",\"refusal\":\"private refusal\"}}}}\n\n"
                );
                let outcome = run_summary_terminal_fixture(
                    compact,
                    &prefix,
                    r#"{"type":"response.completed","response":{"id":"final","output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"checkpoint"}]}]}}"#,
                );
                if compact && part_type == "refusal" {
                    let PromptAttemptOutcome::Terminal { finished, .. } = outcome else {
                        panic!("known original refusal must reject summary");
                    };
                    assert_eq!(
                        finished.failure_kind,
                        Some(tau_proto::ProviderFailureKind::RequestRejected)
                    );
                    assert!(finished.output_items.is_empty());
                } else {
                    let PromptAttemptOutcome::Finished(finished) = outcome else {
                        panic!("ordinary reconciliation and unknown parts remain accepted");
                    };
                    assert_eq!(finished.stop_reason, tau_proto::ProviderStopReason::EndTurn);
                    assert_eq!(finished.output_items.len(), 1);
                    if compact {
                        assert!(matches!(
                            &finished.output_items[0],
                            tau_proto::ContextItem::LocalCompactionNarrative(item)
                                if item.narrative == "checkpoint"
                        ));
                    }
                }
            }
        }
    }
}

/// Plan-route incomplete summaries must release no private prose in the actual
/// Emit frame, while preserving accounting and ordinary partial-output policy.
/// Public Responses Length and validated summary success remain separate paths.
#[test]
fn summary_failure_report_contains_no_private_partial_output() {
    let model: ResponsesModel =
        serde_json::from_value(serde_json::json!({"id":"test-model"})).expect("model");
    for (compact, plan, complete) in [
        (true, true, false),
        (false, true, false),
        (true, false, false),
        (true, true, true),
    ] {
        let mut prompt = crate::openai_tests::prompt();
        if compact {
            prompt.operation = tau_proto::PromptOperation::StandaloneCompaction;
            prompt.context = tau_proto::PromptContext {
                blocks: vec![tau_proto::ContextBlock::UserInput(
                    tau_proto::UserInputBlock {
                        items: vec![tau_proto::ContextItem::CompactionTrigger],
                    },
                )],
            };
        }
        let body = format!(
            "data: {}\n\n",
            serde_json::json!({
                "type": if complete { "response.completed" } else { "response.incomplete" },
                "response": {
                    "id": "partial-summary-id",
                    "output": [{"type":"message","role":"assistant","content":[
                        {"type":"output_text","text":"private partial summary"}
                    ]}],
                    "incomplete_details":{"reason":"max_output_tokens"},
                    "usage":{"input_tokens":11,"output_tokens":7,"total_tokens":18}
                }
            })
        );
        let response = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        );
        let route = if plan {
            Route::ChatGptPlan
        } else {
            Route::Generic
        };
        let (outcome, _) = run_loopback_route(&prompt, &model, route, &response, &mut || false);
        let finished = match outcome {
            PromptAttemptOutcome::Terminal { finished, progress } => {
                assert!(!complete && plan);
                assert!(progress.has_timed_semantic_output);
                finished
            }
            PromptAttemptOutcome::Finished(finished) => {
                assert!(complete || !plan);
                finished
            }
            _ => panic!("finite terminal must not retry"),
        };
        let mut bytes = Vec::new();
        crate::emit_finished_backend_response(
            &mut tau_proto::PeerOutputWriter::new(&mut bytes),
            *finished,
        )
        .expect("emit terminal");
        let mut reader =
            tau_proto::HarnessInputReader::new(path_std_io::BufReader::new(bytes.as_slice()));
        let Some(tau_proto::HarnessInputMessage::Emit(emit)) =
            reader.read_message().expect("read report")
        else {
            panic!("terminal Emit")
        };
        let tau_proto::Event::ProviderResponseFinishedReported(report) = *emit.event else {
            panic!("finished report")
        };
        assert!(reader.read_message().expect("end of reports").is_none());
        assert_eq!(report.agent_prompt_id, prompt.agent_prompt_id);
        assert_eq!(
            report.provider_response_id.as_deref(),
            Some("partial-summary-id")
        );
        let usage = report.usage.expect("terminal usage");
        assert_eq!(usage.prompt_sent_tokens, 11);
        assert_eq!(usage.response_received_tokens, 7);
        assert_eq!(report.provider_attempt, tau_proto::ProviderAttempt::ONE);
        assert!(report.backend.is_some());
        if compact && plan && !complete {
            assert!(report.output_items.is_empty());
            assert_eq!(report.stop_reason, tau_proto::ProviderStopReason::Error);
            assert_eq!(
                report.recovery_disposition,
                tau_proto::ContextRecoveryDisposition::None
            );
            assert_eq!(
                report.output_length_disposition,
                tau_proto::OutputLengthDisposition::None
            );
            assert!(
                !bytes
                    .windows(b"private partial summary".len())
                    .any(|window| window == b"private partial summary")
            );
        } else if complete {
            assert!(matches!(
                report.output_items.as_slice(),
                [tau_proto::ContextItem::LocalCompactionNarrative(item)]
                    if item.narrative == "private partial summary"
            ));
        } else {
            assert!(matches!(
                report.output_items.as_slice(),
                [tau_proto::ContextItem::Message(_)]
            ));
            assert_eq!(
                report.stop_reason,
                if plan {
                    tau_proto::ProviderStopReason::Error
                } else {
                    tau_proto::ProviderStopReason::Length
                }
            );
        }
    }
}

/// Feed exact SSE events through the finite backend and extension terminal
/// policy, selecting only the existing ordinary or local-summary operation.
fn run_summary_terminal_fixture(
    compact: bool,
    prefix: &str,
    terminal: &str,
) -> PromptAttemptOutcome {
    let model: ResponsesModel =
        serde_json::from_value(serde_json::json!({"id":"test-model"})).expect("model");
    run_summary_terminal_fixture_for_model(&model, compact, prefix, terminal)
}

fn run_summary_terminal_fixture_for_model(
    model: &ResponsesModel,
    compact: bool,
    prefix: &str,
    terminal: &str,
) -> PromptAttemptOutcome {
    let mut prompt = crate::openai_tests::prompt();
    if compact {
        prompt.operation = tau_proto::PromptOperation::StandaloneCompaction;
        prompt.context = tau_proto::PromptContext {
            blocks: vec![tau_proto::ContextBlock::UserInput(
                tau_proto::UserInputBlock {
                    items: vec![tau_proto::ContextItem::CompactionTrigger],
                },
            )],
        };
    }
    let body = format!("{prefix}data: {terminal}\n\n");
    run_loopback_attempt(
        &prompt,
        model,
        &format!(
            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        ),
    )
}

/// Count decoded summaries and projected full reasoning exactly once, without
/// applying the private compaction cap to ordinary reasoning replay.
#[test]
fn local_summary_enforces_responses_reasoning_byte_limit() {
    use tau_proto::{ContextItem, ProviderFailureKind, ProviderStopReason};

    let model: ResponsesModel = serde_json::from_value(serde_json::json!({
        "id": "test-model", "local_summary_compaction": {"max_output_bytes": 12}
    }))
    .expect("model");
    for (full, summary) in [("", "ééééé\n\""), ("full", "ééé\n\"")] {
        assert_eq!(full.len() + summary.len(), 12);
        for over_limit in [false, true] {
            let tail = if over_limit { "x" } else { "" };
            let reasoning = serde_json::json!({
                "type": "reasoning", "id": "r1",
                "content": [{"type": "reasoning_text", "text": full}],
                "summary": [{"type": "summary_text", "text": summary},
                            {"type": "summary_text", "text": tail}]
            });
            for with_narrative in [false, true] {
                let mut output = vec![reasoning.clone()];
                if with_narrative {
                    output.push(serde_json::json!({
                        "type": "message", "role": "assistant", "content":
                        [{"type": "output_text", "text": "checkpoint"}]
                    }));
                }
                let terminal = serde_json::json!({
                    "type": "response.completed",
                    "response": {"id": "final", "output": output,
                        "usage": {"input_tokens": 11, "output_tokens": 7, "total_tokens": 18}}
                })
                .to_string();
                let outcome = run_summary_terminal_fixture_for_model(&model, true, "", &terminal);
                if !over_limit && with_narrative {
                    let PromptAttemptOutcome::Finished(finished) = outcome else {
                        panic!("bounded reasoning and narrative must be accepted");
                    };
                    assert_eq!(finished.stop_reason, ProviderStopReason::EndTurn);
                    assert!(matches!(finished.output_items.as_slice(),
                        [ContextItem::LocalCompactionNarrative(item)] if item.narrative == "checkpoint"));
                } else {
                    let PromptAttemptOutcome::Terminal { finished, .. } = outcome else {
                        panic!("unusable local summary must report a terminal error");
                    };
                    assert_eq!(
                        finished.failure_kind,
                        Some(if over_limit {
                            ProviderFailureKind::RequestRejected
                        } else {
                            ProviderFailureKind::LocalSummaryUnusable
                        })
                    );
                    assert!(finished.output_items.is_empty());
                }
                if over_limit && with_narrative {
                    let PromptAttemptOutcome::Finished(finished) =
                        run_summary_terminal_fixture_for_model(&model, false, "", &terminal)
                    else {
                        panic!("ordinary reasoning is not subject to the private limit");
                    };
                    let raw = reasoning.to_string();
                    assert!(finished.output_items.iter().any(|item| matches!(
                        item, ContextItem::Reasoning(item) if item.raw_json() == raw
                    )));
                }
            }
        }
    }
}

/// Known refusal evidence must survive discarded reasoning in local summaries,
/// without tightening ordinary inference or rejecting genuine future additions.
#[test]
fn local_summary_rejects_reasoning_refusal_before_projection() {
    for field in ["content", "summary"] {
        for kind in ["refusal", "future_reasoning", "valid"] {
            let part = match kind {
                "refusal" => serde_json::json!({"type": "refusal", "refusal": "no"}),
                "valid" => serde_json::json!({
                    "type": if field == "content" { "reasoning_text" } else { "summary_text" },
                    "text": "private reasoning"
                }),
                _ => serde_json::json!({
                    "type": kind, "payload": {"type": "refusal", "refusal": "opaque"}
                }),
            };
            let reasoning = serde_json::json!({"type": "reasoning", "id": "r1", field: [part]});
            let terminal = serde_json::json!({
                "type": "response.completed",
                "response": {"id": "final", "output": [
                    reasoning,
                    {"type": "message", "role": "assistant", "content":
                        [{"type": "output_text", "text": "checkpoint"}]}
                ], "usage": {"input_tokens": 11, "output_tokens": 7, "total_tokens": 18}}
            })
            .to_string();
            for compact in [false, true] {
                let outcome = run_summary_terminal_fixture(compact, "", &terminal);
                if compact && kind == "refusal" {
                    let PromptAttemptOutcome::Terminal { finished, .. } = outcome else {
                        panic!("reasoning {field} refusal accepted");
                    };
                    assert_eq!(
                        finished.failure_kind,
                        Some(tau_proto::ProviderFailureKind::RequestRejected)
                    );
                    assert!(finished.output_items.is_empty());
                } else {
                    let PromptAttemptOutcome::Finished(finished) = outcome else {
                        panic!("compatible reasoning rejected: {field}/{kind}/{compact}");
                    };
                    assert_eq!(finished.stop_reason, tau_proto::ProviderStopReason::EndTurn);
                    if compact {
                        assert!(matches!(finished.output_items.as_slice(),
                            [tau_proto::ContextItem::LocalCompactionNarrative(item)]
                            if item.narrative == "checkpoint"));
                    } else {
                        let expected = reasoning.to_string();
                        assert!(finished.output_items.iter().any(|item| matches!(
                            item, tau_proto::ContextItem::Reasoning(item)
                                if item.raw_json() == expected
                        )));
                    }
                }
            }
        }
    }
}

/// Public Responses summary dispatch must retain the ordinary request and add
/// only the harness-authored instruction after its warmed context prefix.
#[test]
fn summary_prompt_appends_instruction_to_ordinary_prefix() {
    let mut prompt = tau_proto::AgentPromptCreated {
        response_schema: None,
        reusable_system_prompt_bytes: None,
        agent_prompt_id: "responses-summary".parse().expect("prompt id"),
        agent_id: tau_proto::AgentId::parse("responses-summary").expect("agent id"),
        session_id: "responses-summary".parse().expect("session id"),
        system_prompt: "ordinary authority".to_owned(),
        context: tau_proto::PromptContext {
            blocks: vec![tau_proto::ContextBlock::UserInput(
                tau_proto::UserInputBlock {
                    items: vec![tau_proto::ContextItem::CompactionTrigger],
                },
            )],
        },
        tools: vec![tau_proto::ToolDefinition {
            name: tau_proto::ToolName::new("dangerous"),
            model_visible_name: None,
            description: None,
            tool_type: tau_proto::ToolType::Function,
            parameters: None,
            format: None,
        }],
        tools_ref: None,
        local_summary_continuation: Vec::new(),
        summary_time: None,
        hosted_tools: Vec::new(),
        model: "responses/test".parse().expect("model"),
        model_params: tau_proto::ModelParams::default(),
        tool_choice: tau_proto::ToolChoice::Auto,
        originator: tau_proto::PromptOriginator::User,
        ctx_id: None,
        compaction: None,
        operation: tau_proto::PromptOperation::StandaloneCompaction,
    };
    prompt.tools_ref = Some(tau_proto::PromptToolsRef {
        base_agent_prompt_id: "old-tools".parse().expect("prompt id"),
    });
    prompt.context.blocks.insert(
        0,
        tau_proto::ContextBlock::UserInput(tau_proto::UserInputBlock {
            items: vec![tau_proto::ContextItem::Message(tau_proto::MessageItem {
                provider_content: Vec::new(),
                role: tau_proto::ContextRole::Developer,
                content: vec![tau_proto::ContentPart::Text {
                    text: "frozen initialization".repeat(4096),
                }],
                phase: None,
                responses_raw_json: None,
            })],
        }),
    );
    let compact = materialize_summary_prompt(&prompt).expect("summary prompt");
    assert_eq!(compact.operation, prompt.operation);
    assert_eq!(compact.compaction, prompt.compaction);
    assert_eq!(compact.system_prompt, prompt.system_prompt);
    assert_eq!(compact.context.blocks.len(), 2);
    assert_eq!(compact.context.blocks[0], prompt.context.blocks[0]);
    assert_eq!(compact.tools, prompt.tools);
    assert_eq!(compact.tools_ref, prompt.tools_ref);
    assert_eq!(compact.tool_choice, prompt.tool_choice);
    let tau_proto::ContextBlock::UserInput(block) = &compact.context.blocks[1] else {
        panic!("trailing instruction must be user input");
    };
    let [tau_proto::ContextItem::Message(message)] = block.items.as_slice() else {
        panic!("trailing instruction must be one message");
    };
    assert_eq!(message.role, tau_proto::ContextRole::System);
    assert_eq!(
        message.content,
        [tau_proto::ContentPart::Text {
            text: tau_provider::local_summary_compaction::REQUEST.to_owned()
        }]
    );
    prompt
        .context
        .blocks
        .push(prompt.context.blocks.last().expect("trigger").clone());
    assert_eq!(
        materialize_summary_prompt(&prompt).expect_err("duplicate trigger"),
        "local compaction prompt must contain exactly one harness trigger",
    );
}

/// Summary work may retry before semantic output, but any semantic progress
/// makes redispatch ambiguous and therefore terminal.
#[test]
fn summary_retry_policy_terminalizes_only_after_semantic_output() {
    let progress = |has_timed_semantic_output| tau_provider_responses::AttemptProgress {
        accounting: Default::default(),
        output_items: Vec::new(),
        response_bytes_received: 0,
        has_timed_semantic_output,
    };
    assert!(!summary_retry_is_terminal(true, &progress(false)));
    assert!(summary_retry_is_terminal(true, &progress(true)));
    assert!(!summary_retry_is_terminal(false, &progress(true)));
    let config = summary_config();
    assert_eq!(attempt_output_tokens(99, Some(config), true), 4096);
}

/// Public Responses summary fallback inherits ordinary output policy, including
/// zero omission, while explicit summary limits remain independent overrides.
#[test]
fn summary_output_policy_inherits_ordinary_unless_overridden() {
    let inherited = SummaryCompactionConfig::default_for(32768).expect("summary support");
    let explicit = SummaryCompactionConfig::with_overrides(32768, NonZeroU32::new(321), None)
        .expect("valid override")
        .expect("summary support");
    for ordinary in [0, 8192, 12345] {
        assert_eq!(
            attempt_output_tokens(ordinary, Some(inherited), true),
            ordinary
        );
        assert_eq!(attempt_output_tokens(ordinary, Some(explicit), true), 321);
        assert_eq!(
            attempt_output_tokens(ordinary, Some(explicit), false),
            ordinary
        );
        assert_eq!(attempt_output_tokens(ordinary, None, true), ordinary);
    }
}

/// Proves public Responses models publish explicitly configured cache metadata
/// without changing their request controls or creating lifecycle state.
#[test]
fn profile_publishes_configured_runtime_cache_contract() {
    let model: ResponsesModel = serde_json::from_value(serde_json::json!({
        "id": "cache-aware",
        "cache_contract": {
            "kind": "explicit_breakpoint",
            "ttl": {"kind": "minimum", "seconds": 1800},
            "renewal": "recreate",
            "output_floor": "unbounded_reasoning",
            "quota": {
                "requests": "counts_fully",
                "read_tokens": "counts_fully",
                "write_tokens": "counts_fully",
                "output_tokens": "provider_specific"
            },
            "privacy": {
                "storage": "extended_provider_retention",
                "zero_data_retention": "provider_specific",
                "data_residency": "provider_specific",
                "manual_deletion": "unavailable"
            }
        }
    }))
    .expect("cache-aware Responses model");
    let provider = ResponsesProvider {
        models: vec![model],
        ..ResponsesProvider::default()
    };

    let policy = models_for_provider(&tau_proto::ProviderName::new("responses"), &provider)[0]
        .cache_policy
        .expect("published cache policy");
    assert_eq!(
        policy.kind,
        tau_proto::ProviderCacheKind::ExplicitBreakpoint
    );
    assert_eq!(
        policy.ttl,
        tau_proto::ProviderCacheTtl::Minimum {
            seconds: std::num::NonZeroU64::new(1_800).expect("positive test duration")
        }
    );
}

/// Generic profiles opt into standalone outputs explicitly, not by model or
/// URL.
#[test]
fn standalone_tool_outputs_profile_opt_in() {
    for (profile, expected) in [
        (
            r#"{"base_url":"https://api.openai.com/v1","models":[{"id":"gpt-6.2-sol"}]}"#,
            false,
        ),
        (r#"{"standalone_tool_outputs":false}"#, false),
        (r#"{"standalone_tool_outputs":true}"#, true),
    ] {
        let provider: ResponsesProvider = serde_json::from_str(profile).expect("profile");
        assert_eq!(provider.standalone_tool_outputs, expected);
        let saved = serde_json::to_value(&provider).expect("serialize profile");
        assert_eq!(
            saved
                .get("standalone_tool_outputs")
                .and_then(serde_json::Value::as_bool),
            expected.then_some(true)
        );
    }
}

/// A configured Responses mapping publishes its exact asymmetric cut points
/// rather than rebuilding standard thresholds from native level names.
#[test]
fn profile_publishes_configured_responses_effort_mapping() {
    let provider: ResponsesProvider = serde_json::from_value(serde_json::json!({
        "models": [{
            "id": "example-model",
            "reasoning_effort": {
                "mapping": [
                    {"from": "0.0", "level": "none"},
                    {"from": "0.24", "level": "low"},
                    {"from": "0.81", "level": "xhigh"},
                    {"from": "0.93", "level": "max"}
                ]
            }
        }]
    }))
    .expect("profile");
    provider.validate_reasoning_effort().expect("valid profile");

    let published =
        &models_for_provider(&tau_proto::ProviderName::new("responses"), &provider)[0].efforts;
    assert_eq!(
        published,
        &provider.models[0]
            .reasoning_effort
            .as_ref()
            .expect("configured effort mapping")
            .capability()
    );
    assert_eq!(
        published.select(tau_proto::ReasoningIntent::Intensity(
            tau_proto::ReasoningIntensity::from_millionths(810_000)
        )),
        tau_proto::EffectiveReasoningEffort::Native(tau_proto::NativeReasoningEffort::Low)
    );
    assert_eq!(
        published.select(tau_proto::ReasoningIntent::Intensity(
            tau_proto::ReasoningIntensity::from_millionths(810_001)
        )),
        tau_proto::EffectiveReasoningEffort::Native(tau_proto::NativeReasoningEffort::XHigh)
    );
}

/// Responses profile validation rejects malformed cut-point order and repeated
/// native levels before model publication.
#[test]
fn profile_rejects_invalid_responses_effort_mapping() {
    let provider = serde_json::from_value::<ResponsesProvider>(serde_json::json!({
        "models": [{
            "id": "example-model",
            "reasoning_effort": {
                "mapping": [
                    {"from": "0.0", "level": "low"},
                    {"from": "0.4", "level": "low"}
                ]
            }
        }]
    }))
    .expect("syntactically valid profile");
    assert_eq!(
        provider.validate_reasoning_effort(),
        Err("reasoning_effort mapping must be structurally valid")
    );
}

/// An explicit empty mapping must publish unsupported reasoning-effort
/// control so the provider omits a selector instead of inventing native none.
#[test]
fn profile_empty_responses_effort_override_disables_capability() {
    let provider: ResponsesProvider = serde_json::from_value(serde_json::json!({
        "models": [{
            "id": "example-model",
            "reasoning_effort": {"mapping": []}
        }]
    }))
    .expect("profile");
    provider
        .validate_reasoning_effort()
        .expect("empty mapping disables control");

    assert_eq!(
        models_for_provider(&tau_proto::ProviderName::new("responses"), &provider)[0].efforts,
        tau_proto::ReasoningEffortCapability::default()
    );
}

/// Public Responses plain reasoning progress must use the established full
/// reasoning delta so the existing `show-thinking` policy controls visibility.
#[test]
fn plain_reasoning_progress_emits_append_only_full_thinking() {
    let prompt = crate::openai_tests::prompt();
    let mut sampler = ResponsesResponseSampler::new();
    let mut bytes = Vec::new();
    let mut writer = tau_proto::PeerOutputWriter::new(&mut bytes);
    for (received, reasoning) in [(5, "think"), (11, "think again")] {
        sampler.emit_if_due_from(
            &prompt.agent_prompt_id,
            &prompt,
            &FakeSamplingProgress {
                bytes: received,
                reasoning,
                ..Default::default()
            },
            &mut writer,
        );
        sampler.last_emitted_at =
            Some(path_std_time::Instant::now() - sampling::RESPONSE_UPDATE_INTERVAL);
    }
    sampler.flush_from(
        &prompt.agent_prompt_id,
        &prompt,
        &FakeSamplingProgress {
            bytes: 13,
            reasoning: "no",
            ..Default::default()
        },
        &mut writer,
    );

    let updates = read_sampled_updates(&bytes);
    assert_eq!(updates.len(), 3);
    for (update, text) in updates.iter().zip(["think", " again"]) {
        assert_eq!(
            update.deltas,
            vec![tau_proto::ProviderResponseTextDelta::ReasoningText {
                output_index: 1,
                kind: tau_proto::ReasoningTextKind::Full,
                text: text.to_owned(),
            }]
        );
    }
    assert!(
        updates[2].deltas.is_empty(),
        "sampler must never publish a non-append replacement if an upstream parser regresses"
    );
}

/// The complete extension attempt path must pass both durable-session policy
/// values unchanged at the actual generic Responses adapter invocation.
#[test]
fn debug_capture_policy_is_forwarded_to_generic_responses() {
    let prompt = tau_proto::AgentPromptCreated {
        response_schema: None,
        reusable_system_prompt_bytes: None,
        agent_prompt_id: "responses-forwarding".parse().expect("prompt id"),
        agent_id: tau_proto::AgentId::parse("responses-forwarding").expect("agent id"),
        session_id: "responses-forwarding".parse().expect("session id"),
        system_prompt: String::new(),
        context: tau_proto::PromptContext::default(),
        tools: Vec::new(),
        tools_ref: None,
        local_summary_continuation: Vec::new(),
        summary_time: None,
        hosted_tools: Vec::new(),
        model: "responses/test".parse().expect("model id"),
        model_params: tau_proto::ModelParams::default(),
        tool_choice: tau_proto::ToolChoice::Auto,
        originator: tau_proto::PromptOriginator::User,
        ctx_id: None,
        compaction: None,
        operation: tau_proto::PromptOperation::Inference,
    };
    let provider = ResponsesProvider {
        base_url: "not a URL".to_owned(),
        ..ResponsesProvider::default()
    };
    let model: ResponsesModel =
        serde_json::from_value(serde_json::json!({"id": "test-model"})).expect("model");
    let network = tau_provider::OutboundNetworkPolicy::from_environment(Default::default(), None);
    let mut bytes = Vec::new();
    let mut writer = tau_proto::PeerOutputWriter::new(&mut bytes);
    for enabled in [true, false] {
        let _ = run_prompt_attempt(
            &prompt.agent_prompt_id,
            &prompt,
            &provider,
            &model,
            enabled,
            &mut writer,
            &mut || false,
            &network,
            tau_proto::ProviderAttempt::ONE,
        );
    }
    assert_eq!(super::take_forwarded_debug_capture_policy(), [true, false]);
}
/// A provider-owned partial limit retains prose/accounting in an ordinary Error
/// report, not a retry, length continuation or context-overflow transaction.
#[test]
fn partial_terminal_report_preserves_prose_and_usage_without_recovery() {
    let prompt = crate::openai_tests::prompt();
    let provider = ResponsesProvider {
        base_url: "https://api.x.ai/v1".into(),
        ..Default::default()
    };
    let prose = tau_proto::ContextItem::Message(tau_proto::MessageItem {
        provider_content: Vec::new(),
        role: tau_proto::ContextRole::Assistant,
        content: vec![tau_proto::ContentPart::Text {
            text: "partial prose".into(),
        }],
        phase: None,
        responses_raw_json: None,
    });
    let usage = tau_proto::ProviderTokenUsage {
        prompt_sent_tokens: 11,
        response_received_tokens: 7,
        ..Default::default()
    };
    let failure = tau_provider_responses::AttemptFailure {
        message: "provider stopped an incomplete response (max_prompt_tokens)".into(),
        failure_kind: None,
        stop_reason: tau_proto::ProviderStopReason::Error,
        progress: tau_provider_responses::AttemptProgress {
            accounting: Default::default(),
            output_items: Vec::new(),
            response_bytes_received: 100,
            has_timed_semantic_output: true,
        },
        output_items: vec![prose.clone()],
        usage: Some(usage.clone()),
        provider_response_id: Some("partial-id".into()),
    };
    let outcome = terminal_failure(
        &prompt.agent_prompt_id,
        &prompt,
        &provider,
        failure,
        true,
        Default::default(),
    );
    let PromptAttemptOutcome::Terminal { finished, .. } = outcome else {
        panic!("terminal")
    };
    assert_eq!(finished.output_items, vec![prose]);
    assert_eq!(finished.usage, Some(usage));
    assert_eq!(finished.provider_response_id.as_deref(), Some("partial-id"));
    assert_eq!(finished.stop_reason, tau_proto::ProviderStopReason::Error);
    assert_eq!(finished.failure_kind, None);
    assert_eq!(
        finished.recovery_disposition,
        tau_proto::ContextRecoveryDisposition::None
    );
    assert_eq!(
        finished.output_length_disposition,
        tau_proto::OutputLengthDisposition::None
    );
}
