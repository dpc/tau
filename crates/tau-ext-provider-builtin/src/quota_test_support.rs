//! Feature-gated causal quota-recovery provider fixture.

use std::collections as path_std_collections;
use std::num::NonZeroU32;
use std::os::unix::net::UnixStream;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tau_proto::{
    CborValue, ContextItem, Event, HarnessInputMessage, ProviderResponseFinishedReport,
    ProviderStopReason, ToolCallItem, ToolName, ToolType,
};
use tau_provider::retry_policy::RetryClass;

use super::*;

/// Runs finite attempts only: one usage-window failure, a tool-call success,
/// and one tool-result continuation. The harness fixture owns the manual retry.
///
/// This entrypoint exists only behind `quota-test-support`; production builds
/// neither expose nor compile the fixture.
pub fn run_quota_recovery_fixture(reader: UnixStream, writer: UnixStream) -> Result<(), String> {
    let executions = Arc::new(Mutex::new(Vec::new()));
    let observed = Arc::clone(&executions);
    let executor: PromptExecutor = Arc::new(move |execution| {
        let prompt = &execution.job.prompt;
        let is_continuation = prompt
            .context
            .flatten()
            .iter()
            .any(|item| matches!(item, ContextItem::ToolResult(_)));
        let attempt = execution.job.attempt;
        observed.lock().expect("fixture executions").push((
            execution.job.agent_prompt_id.clone(),
            attempt.get(),
            is_continuation,
        ));
        if attempt == tau_proto::ProviderAttempt::ONE && !is_continuation {
            let PromptBackend::Responses(_config) = &execution.job.backend else {
                panic!("fixture requires Responses backend");
            };
            let decision = RetryDecision::new(RetryClass::UsageWindow)
                .with_retry_after(Some(Duration::from_secs(432_000)));
            send_worker_message(
                &execution.output_tx,
                &execution.output_waker,
                WorkerMessage::Retry {
                    job: Box::new(execution.job),
                    decision,
                    live_detail: None,
                    canonical_unauthorized: false,
                    terminal_backend: None,
                },
            )
            .expect("report finite fixture failure");
            return;
        }

        let output_items = if is_continuation {
            vec![ContextItem::Message(tau_proto::MessageItem {
                provider_content: Vec::new(),
                role: tau_proto::ContextRole::Assistant,
                content: vec![tau_proto::ContentPart::Text {
                    text: "quota fixture complete".to_owned(),
                }],
                phase: None,
                responses_raw_json: None,
            })]
        } else {
            vec![ContextItem::ToolCall(ToolCallItem {
                call_id: "quota-fixture-call".into(),
                name: ToolName::new("echo"),
                tool_type: ToolType::Function,
                arguments: CborValue::Text("deterministic fixture result".to_owned()),
                raw_arguments_json: Some("\"deterministic fixture result\"".to_owned()),
                responses_envelope: None,
            })]
        };
        let finished = ProviderResponseFinishedReport {
            dispatch_to_first_semantic_us: None,
            compaction_input_bytes: None,
            error_category: None,
            automatic_compaction_decision: None,
            estimated_api_cost_rates: None,
            estimated_api_cost_increment: None,
            agent_prompt_id: execution.job.agent_prompt_id.clone(),
            agent_id: prompt.agent_id.clone(),
            output_items,
            stop_reason: if is_continuation {
                ProviderStopReason::EndTurn
            } else {
                ProviderStopReason::ToolCalls
            },
            error: None,
            failure_kind: None,
            context_limit_telemetry: None,
            recovery_disposition: tau_proto::ContextRecoveryDisposition::None,
            output_length_disposition: tau_proto::OutputLengthDisposition::None,
            originator: prompt.originator.clone(),
            usage: None,
            compaction_original_input_tokens: None,
            compaction_output_tokens: None,
            backend: None,
            provider_attempt: Default::default(),
            provider_response_id: None,
            ws_pool_delta: None,
        };
        execution
            .frame_writer()
            .send_report(HarnessInputMessage::emit_transient(
                Event::ProviderResponseFinishedReported(finished),
            ))
            .expect("write fixture terminal");
    });

    let mut providers = path_std_collections::BTreeMap::new();
    providers.insert(
        ProviderName::new(CHATGPT_PROVIDER_NAME),
        BuiltinProviderProfile::Chatgpt(ChatGptProfile {
            application_idle_timeout_secs: NonZeroU32::new(300).expect("positive"),
            image_generation: false,
            native_compaction: true,
            auth: OpenAiAuth {
                access_token: "fixture-access".to_owned(),
                refresh_token: String::new(),
                expires_at_ms: u64::MAX,
                account_id: Some("fixture-account".to_owned()),
            },
            codemode: Default::default(),
            cache_diagnostics: Default::default(),
        }),
    );
    let profiles = BuiltinProviderProfiles {
        providers,
        // This fixture owns only an in-memory fake bearer. A stored reference
        // would ask the real harness for a nonexistent Secret and replace it.
        credentials: Default::default(),
        missing_logins: Default::default(),
    };
    let reload_profiles = profiles.clone();
    run_inner_with_prompt_executor(
        reader,
        writer,
        profiles,
        move |_| reload_profiles.clone(),
        2,
        executor,
    )
    .map_err(|error| error.to_string())?;
    let executions = executions.lock().expect("fixture executions");
    let shape = executions
        .iter()
        .map(|(_, attempt, continuation)| (*attempt, *continuation))
        .collect::<Vec<_>>();
    let distinct_ids = executions
        .iter()
        .map(|(id, _, _)| id)
        .collect::<std::collections::HashSet<_>>();
    if shape != [(1, false), (2, false), (1, true)] || distinct_ids.len() != 3 {
        return Err(format!("unexpected finite fixture executions: {shape:?}"));
    }
    Ok(())
}
