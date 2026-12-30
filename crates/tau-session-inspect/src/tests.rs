use std::io::Write as _;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::{collections as path_std_collections, fs as path_std_fs, io as path_std_io};

use opentelemetry_proto::tonic::collector::trace as path_opentelemetry_proto_tonic_collector_trace;
use tau_config::settings::AgentTraceExportPolicy;
use tau_proto::{
    AgentId, ContextRole, Event, MessageItem, SessionAgentLoaded, SessionId, ToolType,
};

use super::*;

mod failed_attempt;

/// Restores fixture permissions if a recursively read-only trace test exits
/// early.
#[cfg(unix)]
struct ReadOnlyTreeRestore {
    /// Original Unix modes for every fixture path.
    permissions: Vec<(PathBuf, u32)>,
}

#[cfg(unix)]
impl ReadOnlyTreeRestore {
    /// Removes write access from every existing fixture path.
    fn make(root: &std::path::Path) -> path_std_io::Result<Self> {
        let mut paths = Vec::new();
        collect_paths(root, &mut paths)?;
        let mut permissions = Vec::with_capacity(paths.len());
        for path in &paths {
            let mode = path_std_fs::metadata(path)?.permissions().mode();
            permissions.push((path.clone(), mode));
        }
        let restore = Self { permissions };
        for (path, mode) in &restore.permissions {
            path_std_fs::set_permissions(path, path_std_fs::Permissions::from_mode(mode & !0o222))?;
        }
        Ok(restore)
    }

    /// Restores the fixture's original modes before its temporary directory
    /// drops.
    fn restore(&mut self) -> path_std_io::Result<()> {
        while let Some((path, mode)) = self.permissions.last() {
            path_std_fs::set_permissions(path, path_std_fs::Permissions::from_mode(*mode))?;
            self.permissions.pop();
        }
        Ok(())
    }
}

#[cfg(unix)]
impl Drop for ReadOnlyTreeRestore {
    fn drop(&mut self) {
        let _ = self.restore();
    }
}

/// Collects `root` and every descendant before a test removes directory write
/// access.
#[cfg(unix)]
fn collect_paths(root: &std::path::Path, paths: &mut Vec<PathBuf>) -> path_std_io::Result<()> {
    paths.push(root.to_path_buf());
    if root.is_dir() {
        for entry in path_std_fs::read_dir(root)? {
            collect_paths(&entry?.path(), paths)?;
        }
    }
    Ok(())
}

/// Recursively captures fixture paths and file bodies so read-only inspection
/// tests reject both visible output failures and accidental source mutations.
fn source_tree_snapshot(
    root: &std::path::Path,
) -> path_std_io::Result<path_std_collections::BTreeMap<PathBuf, Option<Vec<u8>>>> {
    let mut snapshot = path_std_collections::BTreeMap::new();
    source_tree_snapshot_into(root, PathBuf::new(), &mut snapshot)?;
    Ok(snapshot)
}

/// Adds one source-tree entry and its descendants to a deterministic snapshot.
fn source_tree_snapshot_into(
    path: &std::path::Path,
    relative_path: PathBuf,
    snapshot: &mut path_std_collections::BTreeMap<PathBuf, Option<Vec<u8>>>,
) -> path_std_io::Result<()> {
    if path.is_dir() {
        snapshot.insert(relative_path.clone(), None);
        for entry in path_std_fs::read_dir(path)? {
            let entry = entry?;
            source_tree_snapshot_into(
                &entry.path(),
                relative_path.join(entry.file_name()),
                snapshot,
            )?;
        }
    } else {
        snapshot.insert(relative_path, Some(path_std_fs::read(path)?));
    }
    Ok(())
}

fn export_trace(
    agents_dir: &std::path::Path,
    agent_id: &AgentId,
    descendants: DescendantSelection,
    format: AgentTraceFormat,
) -> Result<String, InspectError> {
    let mut prepared = prepare_agent_trace(agents_dir, agent_id, descendants, format)?;
    let mut bytes = Vec::new();
    prepared.copy_to(&mut bytes)?;
    String::from_utf8(bytes).map_err(|error| {
        InspectError::Io(path_std_io::Error::new(
            path_std_io::ErrorKind::InvalidData,
            error,
        ))
    })
}

pub(super) fn create_trace_agent(
    agents_dir: &std::path::Path,
    agent_id: &str,
    creator: tau_proto::AgentCreator,
    parent_agent: Option<&str>,
    timestamp: u64,
) {
    let agent_id = AgentId::parse(agent_id).expect("agent id");
    let mut store = tau_core::AgentStore::open_fixture(agents_dir).expect("agent store");
    store
        .append_agent_event_at(
            agent_id.as_str(),
            None,
            tau_core::AgentEventParent::InheritHead,
            Event::AgentStarted(tau_proto::AgentStarted {
                agent_id: agent_id.clone(),
                creator: Some(creator),
                parent_agent: parent_agent.map(|id| AgentId::parse(id).expect("parent id")),
                role: "trace-test".to_owned(),
                display_name: None,
                metadata: Vec::new(),
                ephemeral: false,
            }),
            tau_proto::UnixMicros::new(timestamp),
        )
        .expect("agent creation");
}

fn append_trace_prompt(agents_dir: &std::path::Path, agent_id: &str, text: &str, timestamp: u64) {
    let agent_id = AgentId::parse(agent_id).expect("agent id");
    let mut store = tau_core::AgentStore::open_fixture(agents_dir).expect("agent store");
    store
        .append_agent_event_at(
            agent_id.as_str(),
            None,
            tau_core::AgentEventParent::InheritHead,
            Event::AgentPromptSubmitted(tau_proto::AgentPromptSubmitted {
                internal_content: None,
                delayed: false,
                agent_id: agent_id.clone(),
                inference_activation: false,
                text: text.to_owned(),
                trusted_internal_spans: Vec::new(),
                message_class: tau_proto::PromptMessageClass::User,
                internal_kind: None,
                originator: tau_proto::PromptOriginator::User,
                submission_source: tau_proto::PromptSubmissionSource::HumanUi,
                display_name: None,
                ctx_id: None,
            }),
            tau_proto::UnixMicros::new(timestamp + 1),
        )
        .expect("prompt append");
}

pub(super) fn append_trace_prompt_lifecycle(
    agents_dir: &std::path::Path,
    agent_id: &str,
    prompt_id: &str,
    timestamp: u64,
) {
    let agent_id = AgentId::parse(agent_id).expect("agent id");
    let mut store = tau_core::AgentStore::open_fixture(agents_dir).expect("agent store");
    store
        .append_agent_event_at(
            agent_id.as_str(),
            None,
            tau_core::AgentEventParent::InheritHead,
            Event::AgentInferenceDispatchStarted(tau_proto::AgentInferenceDispatchStarted {
                agent_id: agent_id.clone(),
                transaction_id: None,
                agent_prompt_id: prompt_id
                    .parse::<tau_proto::AgentPromptId>()
                    .expect("known-safe AgentPromptId must be valid"),
                through: tau_proto::AgentHead::Root,
                model: "provider/model".into(),
                operation: tau_proto::PromptOperation::Inference,
                activation_cut: tau_proto::AgentHead::Root,
                output_length_continuation: None,
            }),
            tau_proto::UnixMicros::new(timestamp),
        )
        .expect("inference dispatch");
    store
        .append_agent_event_at(
            agent_id.as_str(),
            None,
            tau_core::AgentEventParent::InheritHead,
            Event::AgentPromptStarted(tau_proto::AgentPromptStarted {
                compaction_recall_blob: None,
                agent_prompt_id: prompt_id
                    .parse::<tau_proto::AgentPromptId>()
                    .expect("known-safe AgentPromptId must be valid"),
                agent_id: agent_id.clone(),
                session_id: "trace-session"
                    .parse::<tau_proto::SessionId>()
                    .expect("known-safe SessionId must be valid"),
                model: "provider/model".into(),
                model_params: Some(Default::default()),
                outer_turn_id: None,
                operation: tau_proto::PromptOperation::Inference,
                originator: tau_proto::PromptOriginator::User,
                ctx_id: None,
            }),
            tau_proto::UnixMicros::new(timestamp),
        )
        .expect("prompt start");
}

/// Appends a valid standalone-compaction materialization prefix so the
/// performance projection can prove that non-inference operations are excluded.
fn append_trace_compaction_prompt(
    agents_dir: &std::path::Path,
    agent_id: &str,
    prompt_id: &str,
    timestamp: u64,
) {
    let agent_id = AgentId::parse(agent_id).expect("agent id");
    let mut store = tau_core::AgentStore::open_fixture(agents_dir).expect("agent store");
    store
        .append_agent_event_at(
            agent_id.as_str(),
            None,
            tau_core::AgentEventParent::InheritHead,
            Event::AgentStandaloneCompactionStarted(tau_proto::AgentStandaloneCompactionStarted {
                agent_id: agent_id.clone(),
                transaction_id: tau_proto::CompactionTransactionId::parse("compact-transaction")
                    .expect("transaction id"),
                compact_prompt_id: prompt_id
                    .parse::<tau_proto::AgentPromptId>()
                    .expect("known-safe AgentPromptId must be valid"),
                cut: tau_proto::AgentHead::Root,
                resume_through: None,
                model: "provider/model".into(),
                operation: tau_proto::PromptOperation::StandaloneCompaction,
                originator: tau_proto::PromptOriginator::User,
                supersedes: None,
                trigger: tau_proto::StandaloneCompactionTrigger::Manual,
            }),
            tau_proto::UnixMicros::new(timestamp),
        )
        .expect("compaction start");
    store
        .append_agent_event_at(
            agent_id.as_str(),
            None,
            tau_core::AgentEventParent::InheritHead,
            Event::AgentPromptStarted(tau_proto::AgentPromptStarted {
                compaction_recall_blob: None,
                agent_prompt_id: prompt_id
                    .parse::<tau_proto::AgentPromptId>()
                    .expect("known-safe AgentPromptId must be valid"),
                agent_id: agent_id.clone(),
                session_id: "trace-session"
                    .parse::<tau_proto::SessionId>()
                    .expect("known-safe SessionId must be valid"),
                model: "provider/model".into(),
                model_params: Some(Default::default()),
                outer_turn_id: None,
                operation: tau_proto::PromptOperation::StandaloneCompaction,
                originator: tau_proto::PromptOriginator::User,
                ctx_id: None,
            }),
            tau_proto::UnixMicros::new(timestamp + 1),
        )
        .expect("compaction prompt start");
}

fn append_trace_compaction_correction(
    agents_dir: &std::path::Path,
    agent_id: &str,
    timestamp: u64,
) {
    let agent_id = AgentId::parse(agent_id).expect("agent id");
    let session_id = tau_proto::SessionId::parse("trace-session").expect("session id");
    let transaction_id =
        tau_proto::CompactionTransactionId::parse("compact-transaction").expect("transaction id");
    let prompt_id = tau_proto::AgentPromptId::parse("prompt-compaction").expect("prompt id");
    let model: tau_proto::ModelId = "provider/model".into();
    let rates = tau_proto::ESTIMATED_API_COST_FALLBACK;
    let mut store = tau_core::AgentStore::open_fixture(agents_dir).expect("agent store");
    store
        .append_agent_event_at(
            agent_id.as_str(),
            None,
            tau_core::AgentEventParent::InheritHead,
            Event::ProviderStandaloneExecutionAccounted(
                tau_proto::ProviderStandaloneExecutionAccounted {
                    session_id: session_id.clone(),
                    agent_id: agent_id.clone(),
                    agent_prompt_id: prompt_id.clone(),
                    logical_attempt: tau_proto::ProviderAttempt::ONE,
                    transaction_id: transaction_id.clone(),
                    model: model.clone(),
                    backend: None,
                    usage: tau_proto::StandaloneExecutionUsage::Unknown,
                    estimated_api_cost_rates: Some(rates),
                    estimated_api_cost_increment: None,
                    output: tau_proto::StandaloneExecutionOutput::Rejected,
                    finality:
                        tau_proto::StandaloneExecutionAccountingFinality::AwaitingCancelledTerminal,
                },
            ),
            tau_proto::UnixMicros::new(timestamp),
        )
        .expect("initial cancellation accounting");
    let usage = tau_proto::ProviderTokenUsage {
        model: Some(model.clone()),
        prompt_sent_tokens: 100,
        prompt_cached_tokens: 40,
        response_received_tokens: 5,
        ..Default::default()
    };
    store
        .append_agent_event_at(
            agent_id.as_str(),
            None,
            tau_core::AgentEventParent::InheritHead,
            Event::ProviderStandaloneExecutionAccountingCorrected(
                tau_proto::ProviderStandaloneExecutionAccountingCorrected {
                    session_id,
                    agent_id: agent_id.clone(),
                    agent_prompt_id: prompt_id,
                    logical_attempt: tau_proto::ProviderAttempt::ONE,
                    transaction_id: transaction_id.clone(),
                    model,
                    backend: Some(private_backend()),
                    estimated_api_cost_increment: Some(tau_proto::EstimatedApiCost::for_usage(
                        &usage, rates,
                    )),
                    usage: tau_proto::StandaloneExecutionUsage::Known(usage),
                    estimated_api_cost_rates: Some(rates),
                    output: tau_proto::StandaloneExecutionOutput::Rejected,
                },
            ),
            tau_proto::UnixMicros::new(timestamp + 1),
        )
        .expect("late cancellation correction");
    let second_usage = tau_proto::ProviderTokenUsage {
        model: Some("provider/model".into()),
        prompt_sent_tokens: 50,
        prompt_cached_tokens: 10,
        response_received_tokens: 2,
        ..Default::default()
    };
    store
        .append_agent_event_at(
            agent_id.as_str(),
            None,
            tau_core::AgentEventParent::InheritHead,
            Event::ProviderStandaloneExecutionAccounted(
                tau_proto::ProviderStandaloneExecutionAccounted {
                    session_id: tau_proto::SessionId::parse("trace-session").expect("session id"),
                    agent_id: agent_id.clone(),
                    agent_prompt_id: tau_proto::AgentPromptId::parse("prompt-compaction")
                        .expect("prompt id"),
                    logical_attempt: tau_proto::ProviderAttempt::new(2).expect("attempt two"),
                    transaction_id: transaction_id.clone(),
                    model: "provider/model".into(),
                    backend: Some(private_backend()),
                    estimated_api_cost_increment: Some(tau_proto::EstimatedApiCost::for_usage(
                        &second_usage,
                        rates,
                    )),
                    usage: tau_proto::StandaloneExecutionUsage::Known(second_usage),
                    estimated_api_cost_rates: Some(rates),
                    output: tau_proto::StandaloneExecutionOutput::Rejected,
                    finality: tau_proto::StandaloneExecutionAccountingFinality::Final,
                },
            ),
            tau_proto::UnixMicros::new(timestamp + 2),
        )
        .expect("second final attempt");
    store
        .append_agent_event_at(
            agent_id.as_str(),
            None,
            tau_core::AgentEventParent::InheritHead,
            Event::AgentStandaloneCompactionFailed(tau_proto::AgentStandaloneCompactionFailed {
                agent_id: agent_id.clone(),
                transaction_id,
                cut: tau_proto::AgentHead::Root,
                reason: tau_proto::StandaloneCompactionFailureReason::Cancelled,
                resume_through: None,
                context_retreat: None,
                output_length_continuation: None,
                error_category: None,
                incomplete_response: None,
            }),
            tau_proto::UnixMicros::new(timestamp + 3),
        )
        .expect("compaction terminal");
}

fn private_backend() -> tau_proto::ProviderBackend {
    tau_proto::ProviderBackend {
        kind: tau_proto::ProviderBackendKind::PublicResponses,
        base_url: "https://private-backend-sentinel.invalid/secret".to_owned(),
        transport: tau_proto::ProviderBackendTransport::HttpSse,
        stale_chain_fallback: true,
    }
}

/// Appends one timestamp-controlled content-free terminal accounting fact.
fn append_trace_provider_terminal(
    agents_dir: &std::path::Path,
    agent_id: &str,
    prompt_id: &str,
    timestamp: u64,
    usage: Option<tau_proto::ProviderTokenUsage>,
    cost_picodollars: Option<u64>,
) {
    try_append_trace_provider_terminal(
        agents_dir,
        agent_id,
        prompt_id,
        timestamp,
        usage,
        cost_picodollars,
    )
    .expect("provider terminal");
}

fn try_append_trace_provider_terminal(
    agents_dir: &std::path::Path,
    agent_id: &str,
    prompt_id: &str,
    timestamp: u64,
    usage: Option<tau_proto::ProviderTokenUsage>,
    cost_picodollars: Option<u64>,
) -> Result<tau_core::AgentAppendOutcome, tau_core::AgentStoreError> {
    let agent_id = AgentId::parse(agent_id).expect("agent id");
    let mut store = tau_core::AgentStore::open_fixture(agents_dir).expect("agent store");
    store.append_agent_event_at(
        agent_id.as_str(),
        None,
        tau_core::AgentEventParent::InheritHead,
        Event::ProviderResponseFinished(tau_proto::ProviderResponseFinished {
            dispatch_to_first_semantic_us: None,
            compaction_input_bytes: None,
            error_category: None,
            automatic_compaction_decision: None,
            agent_prompt_id: prompt_id
                .parse::<tau_proto::AgentPromptId>()
                .expect("known-safe AgentPromptId must be valid"),
            agent_id: agent_id.clone(),
            output_items: vec![assistant_message("private response")],
            stop_reason: tau_proto::ProviderStopReason::EndTurn,
            error: Some("private provider error".to_owned()),
            failure_kind: None,
            context_limit_telemetry: None,
            interrupted_retry: false,
            accepted_trailer_text: Vec::new(),
            full_tool_call_displays: Vec::new(),
            streamed_tool_items: Vec::new(),
            final_status_disposition: tau_proto::FinalStatusDisposition::Accepted,
            recovery_disposition: tau_proto::ContextRecoveryDisposition::None,
            output_length_disposition: tau_proto::OutputLengthDisposition::None,
            originator: tau_proto::PromptOriginator::User,
            usage,
            estimated_api_cost_increment: cost_picodollars
                .map(tau_proto::EstimatedApiCost::from_picodollars),
            estimated_api_cost_rates: None,
            compaction_original_input_tokens: None,
            compaction_output_tokens: None,
            backend: Some(private_backend()),
            provider_attempt: Default::default(),
            provider_response_id: None,
            ws_pool_delta: None,
        }),
        tau_proto::UnixMicros::new(timestamp),
    )
}

fn append_background_tool_lifecycle(agents_dir: &std::path::Path, agent_id: &str, call_id: &str) {
    append_background_tool_calls(
        agents_dir,
        agent_id,
        &[(call_id, "background_test", "argument")],
    );
}

fn append_background_tool_calls(
    agents_dir: &std::path::Path,
    agent_id: &str,
    calls: &[(&str, &str, &str)],
) {
    let agent_id = AgentId::parse(agent_id).expect("agent id");
    let mut store = tau_core::AgentStore::open_fixture(agents_dir).expect("agent store");
    store.bind_trace_origin(
        "trace-session".parse().expect("fixture session"),
        Path::new("/trace-project"),
    );
    let declaration = store
        .append_agent_event(
            agent_id.as_str(),
            None,
            Event::ProviderResponseFinished(tau_proto::ProviderResponseFinished {
                dispatch_to_first_semantic_us: None,
                compaction_input_bytes: None,
                error_category: None,
                automatic_compaction_decision: None,
                agent_prompt_id: "prompt-background"
                    .parse::<tau_proto::AgentPromptId>()
                    .expect("known-safe AgentPromptId must be valid"),
                agent_id: agent_id.clone(),
                output_items: calls
                    .iter()
                    .map(|(call_id, name, argument)| {
                        ContextItem::ToolCall(tau_proto::ToolCallItem {
                            call_id: (*call_id).into(),
                            name: tau_proto::ToolName::new(*name),
                            tool_type: ToolType::Function,
                            arguments: tau_proto::CborValue::Text((*argument).to_owned()),
                            raw_arguments_json: None,
                            responses_envelope: None,
                        })
                    })
                    .collect(),
                stop_reason: tau_proto::ProviderStopReason::ToolCalls,
                error: None,
                failure_kind: None,
                context_limit_telemetry: None,
                interrupted_retry: false,
                accepted_trailer_text: Vec::new(),
                full_tool_call_displays: Vec::new(),
                streamed_tool_items: Vec::new(),
                final_status_disposition: tau_proto::FinalStatusDisposition::Accepted,
                recovery_disposition: tau_proto::ContextRecoveryDisposition::None,
                output_length_disposition: tau_proto::OutputLengthDisposition::None,
                originator: tau_proto::PromptOriginator::User,
                usage: None,
                estimated_api_cost_increment: None,
                estimated_api_cost_rates: None,
                compaction_original_input_tokens: None,
                compaction_output_tokens: None,
                backend: None,
                provider_attempt: Default::default(),
                provider_response_id: None,
                ws_pool_delta: None,
            }),
        )
        .expect("provider tool call");
    for (index, (call_id, name, _)) in calls.iter().enumerate() {
        let tool_name = tau_proto::ToolName::new(*name);
        let call = tau_proto::ToolCallRef {
            declaration: declaration.observation_id,
            item_index: u32::try_from(index).expect("small fixture"),
        };
        store
            .append_agent_event(
                agent_id.as_str(),
                None,
                Event::AgentToolDispatchObserved(tau_proto::AgentToolDispatchObserved { call }),
            )
            .expect("dispatch observation");
        store
            .append_agent_event(
                agent_id.as_str(),
                None,
                Event::ProviderToolResult(tau_proto::ToolResult {
                    captured_output: None,
                    presentation: Default::default(),
                    call_id: (*call_id).into(),
                    tool_name: tool_name.clone(),
                    tool_type: ToolType::Function,
                    result: tau_proto::CborValue::Text(format!(
                        "private tool result sentinel for {call_id}"
                    )),
                    provider_content: Vec::new(),
                    kind: tau_proto::ToolResultKind::BackgroundPlaceholder,
                    display: None,
                    originator: tau_proto::PromptOriginator::User,
                }),
            )
            .expect("background placeholder");
        store
            .append_agent_event(
                agent_id.as_str(),
                None,
                Event::AgentToolBackgroundedObserved(tau_proto::AgentToolBackgroundedObserved {
                    call,
                }),
            )
            .expect("background observation");
        let terminal = store
            .append_agent_event(
                agent_id.as_str(),
                None,
                Event::ToolBackgroundResult(tau_proto::ToolBackgroundResult {
                    provider_content: Vec::new(),
                    captured_output: None,
                    call_id: (*call_id).into(),
                    tool_name,
                    tool_type: ToolType::Function,
                    result: tau_proto::CborValue::Text(format!("result-{call_id}")),
                    display: None,
                    originator: tau_proto::PromptOriginator::User,
                }),
            )
            .expect("real background result");
        store
            .append_agent_event(
                agent_id.as_str(),
                None,
                Event::AgentToolTerminalClassified(tau_proto::AgentToolTerminalClassified {
                    call,
                    terminal: terminal.observation_id,
                    cause: tau_proto::ToolTerminalCause::Completed,
                }),
            )
            .expect("terminal classification");
    }
}

fn assistant_message(text: impl Into<String>) -> ContextItem {
    ContextItem::Message(MessageItem {
        provider_content: Vec::new(),
        role: ContextRole::Assistant,
        content: vec![ContentPart::Text { text: text.into() }],
        phase: None,
        responses_raw_json: None,
    })
}

/// Ensures assistant previews preserve the provider output order when a
/// response mixes plain text and tool calls. This prevents `:tree` and
/// session-inspection output from hiding tool calls that explain following
/// messages.
#[test]
fn assistant_preview_represents_multiple_messages_and_tool_calls_in_order() {
    let output_items = vec![
        assistant_message("first"),
        ContextItem::ToolCall(ToolCallItem {
            call_id: "call-1".into(),
            name: tau_proto::ToolName::new("read"),
            tool_type: ToolType::Function,
            arguments: CborValue::Map(vec![(
                CborValue::Text("path".into()),
                CborValue::Text("src/main.rs".into()),
            )]),
            raw_arguments_json: None,
            responses_envelope: None,
        }),
        assistant_message("second"),
    ];

    assert_eq!(
        assistant_output_preview(&output_items).as_deref(),
        Some("first tool.call read src/main.rs second")
    );
    assert_eq!(
        format_session_entry(&AgentEntry::AssistantResponse {
            accepted_trailer_text: Vec::new(),
            provider_response_id: None,
            backend: None,
            output_items: output_items.into(),
            usage: None,
        }),
        "agent: first tool.call read src/main.rs second"
    );
}

/// Ensures all terminal tool results in one model round are represented in
/// inspection output. This protects multi-call rounds from being collapsed to
/// only the first result.
#[test]
fn tool_results_preview_includes_every_result_in_round() {
    let entry = AgentEntry::ToolResults {
        items: vec![
            tau_proto::ToolResultItem {
                presentation: Default::default(),
                call_id: "call-1".into(),
                tool_type: ToolType::Function,
                status: ToolResultStatus::Success,
                output: tau_proto::ToolResponse::from_cbor(&CborValue::Text("ok".into())),
                provider_content: Vec::new(),
            },
            tau_proto::ToolResultItem {
                presentation: Default::default(),
                call_id: "call-2".into(),
                tool_type: ToolType::Function,
                status: ToolResultStatus::Error {
                    message: "failed".into(),
                },
                output: tau_proto::ToolResponse::from_cbor(&CborValue::Null),
                provider_content: Vec::new(),
            },
        ]
        .into(),
    };

    assert_eq!(
        format_session_entry(&entry),
        "tool.result call-1 -> ok; tool.error call-2 -> failed"
    );
}

/// Ensures read-only session inspection does not create missing state
/// directories.
#[test]
fn missing_inspection_roots_are_reported_without_creating_them() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let state_dir = temp_dir.path().join("missing-state");
    let sessions_dir = state_dir.join("sessions");

    assert_eq!(
        session_list_lines(&sessions_dir).expect("session list"),
        vec!["no sessions"]
    );
    assert_eq!(
        session_lines(
            &sessions_dir,
            &tau_proto::SessionId::parse("default").expect("session id"),
        )
        .expect("session lines"),
        vec!["session default not found"]
    );
    assert!(
        !state_dir.exists(),
        "read-only inspection must not create the state directory"
    );
}

/// Ensures path lookup failures are surfaced as inspection errors instead of
/// being flattened into empty/missing inspection output.
#[test]
fn invalid_inspection_roots_return_errors() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let file_parent = temp_dir.path().join("not-a-directory");
    std::fs::write(&file_parent, b"file").expect("write marker file");

    let sessions_dir = file_parent.join("sessions");

    let before = source_tree_snapshot(temp_dir.path()).expect("snapshot fixture");
    assert!(matches!(
        session_list_lines(&sessions_dir),
        Err(InspectError::Io(_))
    ));
    assert_eq!(
        source_tree_snapshot(temp_dir.path()).expect("snapshot after session list"),
        before,
        "session listing must not mutate an invalid source root"
    );
    assert!(matches!(
        session_lines(
            &sessions_dir,
            &tau_proto::SessionId::parse("default").expect("session id")
        ),
        Err(InspectError::Io(_))
    ));
    assert_eq!(
        source_tree_snapshot(temp_dir.path()).expect("snapshot after session show"),
        before,
        "session inspection must not mutate an invalid source root"
    );
}

/// Ensures exact session inspection preserves the store-level error for an
/// existing root that is not a directory while avoiding unrelated journals.
#[test]
fn session_show_rejects_non_directory_store_root() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let sessions_path = temp_dir.path().join("sessions");
    path_std_fs::write(&sessions_path, b"not a directory").expect("marker file");

    let error = session_lines(
        &sessions_path,
        &SessionId::parse("target").expect("known-safe SessionId must be valid"),
    )
    .expect_err("non-directory session root must fail");
    assert!(matches!(
        error,
        InspectError::SessionStore(tau_core::SessionStoreError::Read { path, .. })
            if path == sessions_path
    ));
}

/// Native trace output keeps complete prompt content, emits independently
/// parseable lines, and preserves authoritative per-agent sequence order.
#[test]
fn native_agent_trace_preserves_complete_records_and_order() {
    let temp = tempfile::tempdir().expect("tempdir");
    create_trace_agent(
        temp.path(),
        "agent-root",
        tau_proto::AgentCreator::User,
        None,
        10,
    );
    let content = "full prompt\nreasoning marker; tool args/results; image:data:image/png;base64,AA==; \
                   compaction marker; inter-agent message marker";
    append_trace_prompt(temp.path(), "agent-root", content, 11);

    let output = export_trace(
        temp.path(),
        &AgentId::parse("agent-root").expect("agent id"),
        DescendantSelection::RootOnly,
        AgentTraceFormat::TauJsonl,
    )
    .expect("native export");
    let lines = output
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).expect("independent JSON line"))
        .collect::<Vec<_>>();

    assert_eq!(lines.len(), 3);
    assert_eq!(lines[0]["schema_version"], 0);
    assert_eq!(lines[1]["seq"], 0);
    assert_eq!(lines[2]["seq"], 1);
    fn contains_exact_text(value: &serde_json::Value, expected: &str) -> bool {
        value.as_str() == Some(expected)
            || value.as_array().is_some_and(|values| {
                values
                    .iter()
                    .any(|value| contains_exact_text(value, expected))
            })
            || value.as_object().is_some_and(|values| {
                values
                    .values()
                    .any(|value| contains_exact_text(value, expected))
            })
    }
    assert!(contains_exact_text(&lines[2]["event"], content));
}

/// Descendant discovery follows immutable creator provenance recursively and
/// excludes inheritance-only relations and unrelated durable agents.
#[test]
fn agent_trace_descendants_use_creator_not_parent_agent() {
    let temp = tempfile::tempdir().expect("tempdir");
    create_trace_agent(
        temp.path(),
        "agent-root",
        tau_proto::AgentCreator::User,
        None,
        10,
    );
    create_trace_agent(
        temp.path(),
        "agent-child",
        tau_proto::AgentCreator::Agent {
            session_id: "session-child"
                .parse::<tau_proto::SessionId>()
                .expect("known-safe SessionId must be valid"),
            agent_id: AgentId::parse("agent-root").expect("agent id"),
        },
        None,
        10,
    );
    create_trace_agent(
        temp.path(),
        "agent-grandchild",
        tau_proto::AgentCreator::Agent {
            session_id: "session-grandchild"
                .parse::<tau_proto::SessionId>()
                .expect("known-safe SessionId must be valid"),
            agent_id: AgentId::parse("agent-child").expect("agent id"),
        },
        None,
        9,
    );
    create_trace_agent(
        temp.path(),
        "agent-parent-only",
        tau_proto::AgentCreator::User,
        Some("agent-root"),
        8,
    );
    create_trace_agent(
        temp.path(),
        "agent-unrelated",
        tau_proto::AgentCreator::User,
        None,
        7,
    );

    let output = export_trace(
        temp.path(),
        &AgentId::parse("agent-root").expect("agent id"),
        DescendantSelection::Include,
        AgentTraceFormat::TauJsonl,
    )
    .expect("workflow export");
    let header: serde_json::Value =
        serde_json::from_str(output.lines().next().expect("header")).expect("header JSON");

    assert_eq!(
        header["included_agent_ids"],
        serde_json::json!(["agent-child", "agent-grandchild", "agent-root"])
    );
}

/// An unrelated legacy journal without `seq` cannot abort authenticated
/// descendant traversal rooted at a healthy agent.
#[test]
fn agent_trace_descendants_ignore_unrelated_legacy_creation_record() {
    let temp = tempfile::tempdir().expect("tempdir");
    create_trace_agent(
        temp.path(),
        "agent-root",
        tau_proto::AgentCreator::User,
        None,
        10,
    );
    create_trace_agent(
        temp.path(),
        "agent-child",
        tau_proto::AgentCreator::Agent {
            session_id: "session-child"
                .parse::<tau_proto::SessionId>()
                .expect("known-safe SessionId must be valid"),
            agent_id: AgentId::parse("agent-root").expect("agent id"),
        },
        None,
        11,
    );
    let legacy_dir = temp.path().join("agent-unrelated-legacy");
    std::fs::create_dir(&legacy_dir).expect("legacy agent directory");
    let mut legacy =
        path_std_fs::File::create(legacy_dir.join("events.cbor")).expect("legacy journal");
    legacy
        .write_all(&1_u64.to_le_bytes())
        .and_then(|()| legacy.write_all(&[0xa0]))
        .expect("legacy record missing seq");

    let output = export_trace(
        temp.path(),
        &AgentId::parse("agent-root").expect("agent id"),
        DescendantSelection::Include,
        AgentTraceFormat::TauJsonl,
    )
    .expect("unrelated legacy journal is outside the rooted workflow");
    let header: serde_json::Value =
        serde_json::from_str(output.lines().next().expect("header")).expect("header JSON");

    assert_eq!(
        header["included_agent_ids"],
        serde_json::json!(["agent-child", "agent-root"])
    );
}

/// A descendant with an authenticated creation edge remains in scope and must
/// fail locally when strict full-journal validation finds corruption.
#[test]
fn agent_trace_descendants_reject_reachable_corrupt_journal() {
    let temp = tempfile::tempdir().expect("tempdir");
    create_trace_agent(
        temp.path(),
        "agent-root",
        tau_proto::AgentCreator::User,
        None,
        10,
    );
    create_trace_agent(
        temp.path(),
        "agent-child",
        tau_proto::AgentCreator::Agent {
            session_id: "session-child"
                .parse::<tau_proto::SessionId>()
                .expect("known-safe SessionId must be valid"),
            agent_id: AgentId::parse("agent-root").expect("agent id"),
        },
        None,
        11,
    );
    path_std_fs::OpenOptions::new()
        .append(true)
        .open(temp.path().join("agent-child/events.cbor"))
        .expect("reachable journal")
        .write_all(&[1, 2, 3])
        .expect("corrupt reachable suffix");

    let result = prepare_agent_trace(
        temp.path(),
        &AgentId::parse("agent-root").expect("agent id"),
        DescendantSelection::Include,
        AgentTraceFormat::TauJsonl,
    );

    assert!(matches!(
        result,
        Err(InspectError::AgentStore(
            tau_core::AgentStoreError::Read { .. }
        ))
    ));
}

/// Creator-rooted membership changing after journal capture must return the
/// typed race error before any prepared artifact becomes visible.
#[test]
fn agent_trace_descendants_reject_membership_change_during_snapshot() {
    let temp = tempfile::tempdir().expect("tempdir");
    let root_id = AgentId::parse("agent-root").expect("agent id");
    create_trace_agent(
        temp.path(),
        root_id.as_str(),
        tau_proto::AgentCreator::User,
        None,
        10,
    );

    let result = prepare_agent_trace_for_test(
        temp.path(),
        &root_id,
        DescendantSelection::Include,
        AgentTraceFormat::TauJsonl,
        || {
            create_trace_agent(
                temp.path(),
                "agent-late-child",
                tau_proto::AgentCreator::Agent {
                    session_id: "session-child"
                        .parse::<tau_proto::SessionId>()
                        .expect("known-safe SessionId must be valid"),
                    agent_id: root_id.clone(),
                },
                None,
                11,
            );
        },
    );

    assert!(matches!(
        result,
        Err(InspectError::Trace(AgentTraceError::DescendantsChanged))
    ));
}

/// OTLP trace output is one request object, retains every durable occurrence as
/// a span event, and never invents cross-agent timestamp ordering.
#[test]
fn otlp_agent_trace_is_one_lossy_request_with_raw_events() {
    let temp = tempfile::tempdir().expect("tempdir");
    create_trace_agent(
        temp.path(),
        "agent-root",
        tau_proto::AgentCreator::User,
        None,
        20,
    );
    append_trace_prompt(
        temp.path(),
        "agent-root",
        "later sequence, earlier clock",
        10,
    );

    let output = export_trace(
        temp.path(),
        &AgentId::parse("agent-root").expect("agent id"),
        DescendantSelection::RootOnly,
        AgentTraceFormat::OtlpJson,
    )
    .expect("OTLP export");
    let _: path_opentelemetry_proto_tonic_collector_trace::v1::ExportTraceServiceRequest =
        serde_json::from_str(&output).expect("standard OTLP protobuf JSON");
    let request: serde_json::Value = serde_json::from_str(&output).expect("one OTLP request");
    let spans = request["resourceSpans"][0]["scopeSpans"][0]["spans"]
        .as_array()
        .expect("spans");
    let root = &spans[0];

    assert_eq!(root["startTimeUnixNano"], root["endTimeUnixNano"]);
    assert_eq!(root["events"].as_array().expect("raw events").len(), 2);
    assert!(
        root["attributes"]
            .as_array()
            .expect("attributes")
            .iter()
            .any(|attribute| attribute["key"] == "tau.incomplete"
                && attribute["value"]["boolValue"] == true)
    );
}

/// A store-backed valid prompt lifecycle exposes only durable lifecycle
/// metadata as OTLP input; non-persisted materialized prompts are never
/// claimed.
#[test]
fn otlp_prompt_input_is_durable_lifecycle_metadata() {
    let temp = tempfile::tempdir().expect("tempdir");
    create_trace_agent(
        temp.path(),
        "agent-root",
        tau_proto::AgentCreator::User,
        None,
        1,
    );
    append_trace_prompt_lifecycle(temp.path(), "agent-root", "prompt-1", 2);

    let output = export_trace(
        temp.path(),
        &AgentId::parse("agent-root").expect("agent id"),
        DescendantSelection::RootOnly,
        AgentTraceFormat::OtlpJson,
    )
    .expect("OTLP export");
    let request: serde_json::Value = serde_json::from_str(&output).expect("OTLP request");
    let llm = request["resourceSpans"][0]["scopeSpans"][0]["spans"]
        .as_array()
        .expect("spans")
        .iter()
        .find(|span| {
            span["attributes"].as_array().is_some_and(|attributes| {
                attributes.iter().any(|attribute| {
                    attribute["key"] == "openinference.span.kind"
                        && attribute["value"]["stringValue"] == "LLM"
                })
            })
        })
        .expect("LLM span");
    let input_scope = llm["attributes"]
        .as_array()
        .expect("attributes")
        .iter()
        .find(|attribute| attribute["key"] == "tau.input.scope")
        .expect("input scope");

    assert_eq!(
        input_scope["value"]["stringValue"],
        "lifecycle_metadata_only"
    );
}

/// A valid store-backed background lifecycle serializes exactly one TOOL span
/// whose input is the original start and whose output is the real completion.
#[test]
fn otlp_background_tool_is_one_span_with_real_terminal() {
    let temp = tempfile::tempdir().expect("tempdir");
    create_trace_agent(
        temp.path(),
        "agent-root",
        tau_proto::AgentCreator::User,
        None,
        1,
    );
    append_background_tool_lifecycle(temp.path(), "agent-root", "call-background");

    let output = export_trace(
        temp.path(),
        &AgentId::parse("agent-root").expect("agent id"),
        DescendantSelection::RootOnly,
        AgentTraceFormat::OtlpJson,
    )
    .expect("OTLP export");
    let request: serde_json::Value = serde_json::from_str(&output).expect("OTLP request");
    let tool_spans = request["resourceSpans"][0]["scopeSpans"][0]["spans"]
        .as_array()
        .expect("spans")
        .iter()
        .filter(|span| {
            span["attributes"].as_array().is_some_and(|attributes| {
                attributes.iter().any(|attribute| {
                    attribute["key"] == "openinference.span.kind"
                        && attribute["value"]["stringValue"] == "TOOL"
                })
            })
        })
        .collect::<Vec<_>>();

    assert_eq!(tool_spans.len(), 1);
    let attributes = tool_spans[0]["attributes"].as_array().expect("attributes");
    let attribute = |key| {
        attributes
            .iter()
            .find(|attribute| attribute["key"] == key)
            .and_then(|attribute| attribute["value"]["stringValue"].as_str())
            .expect("string attribute")
    };
    assert!(
        attribute("input.value").contains("\"record_type\":\"provider_tool_call\""),
        "{}",
        attribute("input.value")
    );
    assert!(attribute("output.value").contains("tool.background_result"));
    assert!(attribute("output.value").contains("result-call-background"));
}

/// Multiple provider-declared calls retain only their own compact input and
/// OpenInference tool attributes, avoiding response-wide quadratic expansion.
#[test]
fn otlp_multi_tool_response_projects_each_call_once() {
    let temp = tempfile::tempdir().expect("tempdir");
    create_trace_agent(
        temp.path(),
        "agent-root",
        tau_proto::AgentCreator::User,
        None,
        1,
    );
    let calls = [
        ("call-a", "tool_a", "argument-a"),
        ("call-b", "tool_b", "argument-b"),
        ("call-c", "tool_c", "argument-c"),
    ];
    append_background_tool_calls(temp.path(), "agent-root", &calls);
    let output = export_trace(
        temp.path(),
        &AgentId::parse("agent-root").expect("agent id"),
        DescendantSelection::RootOnly,
        AgentTraceFormat::OtlpJson,
    )
    .expect("OTLP export");
    let request: serde_json::Value = serde_json::from_str(&output).expect("OTLP request");
    let tool_spans = request["resourceSpans"][0]["scopeSpans"][0]["spans"]
        .as_array()
        .expect("spans")
        .iter()
        .filter(|span| {
            span["attributes"].as_array().is_some_and(|attributes| {
                attributes.iter().any(|attribute| {
                    attribute["key"] == "openinference.span.kind"
                        && attribute["value"]["stringValue"] == "TOOL"
                })
            })
        })
        .collect::<Vec<_>>();

    assert_eq!(tool_spans.len(), calls.len());
    for (call_id, name, argument) in calls {
        let span = tool_spans
            .iter()
            .find(|span| {
                span["attributes"].as_array().is_some_and(|attributes| {
                    attributes.iter().any(|attribute| {
                        attribute["key"] == "tau.tool.call_id"
                            && attribute["value"]["stringValue"] == call_id
                    })
                })
            })
            .expect("call span");
        let attributes = span["attributes"].as_array().expect("attributes");
        let attribute = |key| {
            attributes
                .iter()
                .find(|attribute| attribute["key"] == key)
                .and_then(|attribute| attribute["value"]["stringValue"].as_str())
                .expect("string attribute")
        };
        assert_eq!(attribute("tool.name"), name);
        assert!(attribute("tool.parameters").contains(argument));
        assert!(attribute("input.value").contains(call_id));
        for (other_id, _, _) in calls {
            if other_id != call_id {
                assert!(!attribute("input.value").contains(other_id));
            }
        }
        assert!(attribute("output.value").contains(&format!("result-{call_id}")));
    }
}

/// Performance export keeps exact accounting, qualifies journal-wall intervals,
/// reports missing values, includes descendants, and excludes private bodies.
#[test]
fn agent_performance_is_content_free_exact_and_per_agent() {
    let temp = tempfile::tempdir().expect("tempdir");
    create_trace_agent(
        temp.path(),
        "agent-root",
        tau_proto::AgentCreator::User,
        None,
        1,
    );
    create_trace_agent(
        temp.path(),
        "agent-child",
        tau_proto::AgentCreator::Agent {
            agent_id: AgentId::parse("agent-root").expect("root id"),
            session_id: "trace-session"
                .parse::<tau_proto::SessionId>()
                .expect("known-safe SessionId must be valid"),
        },
        Some("agent-root"),
        2,
    );
    append_trace_prompt_lifecycle(temp.path(), "agent-root", "prompt-accounted", 10);
    append_trace_prompt(
        temp.path(),
        "agent-root",
        "private prompt body sentinel",
        11,
    );
    let journal_path = temp.path().join("agent-root/events.cbor");
    let terminal_offset = path_std_fs::metadata(&journal_path).expect("journal").len() as usize;
    append_trace_provider_terminal(
        temp.path(),
        "agent-root",
        "prompt-accounted",
        30,
        Some(tau_proto::ProviderTokenUsage {
            prompt_sent_tokens: 1_000,
            prompt_cached_tokens: 1_100,
            prompt_cache_read_ceiling_tokens: None,
            cache: None,
            response_received_tokens: 25,
            ..Default::default()
        }),
        Some(987_654_321),
    );
    // Reopen an old usage-bearing terminal and append new records to it. The
    // replayed totals below must ignore its conflicting runtime snapshot.
    let mut journal = path_std_fs::read(&journal_path).expect("journal with terminal");
    let mut legacy: serde_json::Value =
        ciborium::from_reader(&journal[terminal_offset + 8..]).expect("terminal CBOR");
    legacy["event"]["payload"]["dispatch_to_first_semantic_us"] = serde_json::json!(0);
    legacy["event"]["payload"]["final_status_disposition"] = serde_json::json!("challenged");
    let usage = &mut legacy["event"]["payload"]["usage"];
    assert!(usage.get("stats").is_none());
    usage["stats"] = serde_json::json!({"total": {"requests": 42, "sent_tokens": 99_999},
        "by_model": {"provider/model": {"received_tokens": 777}}});
    let mut frame = Vec::new();
    ciborium::into_writer(&legacy, &mut frame).expect("encode old terminal");
    journal.truncate(terminal_offset);
    journal.extend_from_slice(&(frame.len() as u64).to_le_bytes());
    journal.extend(frame);
    path_std_fs::write(&journal_path, journal).expect("legacy journal");
    append_trace_prompt_lifecycle(temp.path(), "agent-root", "prompt-missing", 35);
    append_trace_provider_terminal(temp.path(), "agent-root", "prompt-missing", 40, None, None);
    append_trace_prompt_lifecycle(temp.path(), "agent-root", "prompt-zero", 42);
    append_trace_provider_terminal(
        temp.path(),
        "agent-root",
        "prompt-zero",
        43,
        Some(tau_proto::ProviderTokenUsage::default()),
        Some(0),
    );
    append_trace_provider_terminal(
        temp.path(),
        "agent-root",
        "prompt-terminal-only",
        44,
        Some(tau_proto::ProviderTokenUsage::default()),
        Some(0),
    );
    append_trace_compaction_prompt(temp.path(), "agent-root", "prompt-compaction", 50);
    append_trace_compaction_correction(temp.path(), "agent-root", 52);
    append_trace_prompt_lifecycle(temp.path(), "agent-child", "prompt-incomplete", 20);
    append_background_tool_calls(
        temp.path(),
        "agent-child",
        &[(
            "private-tool-call-sentinel",
            "private_tool_name_sentinel",
            "private tool argument sentinel",
        )],
    );

    let output = export_trace(
        temp.path(),
        &AgentId::parse("agent-root").expect("agent id"),
        DescendantSelection::Include,
        AgentTraceFormat::AgentPerformanceJsonl,
    )
    .expect("performance trace");
    assert!(!output.contains("private response"));
    assert!(!output.contains("private provider error"));
    assert!(!output.contains("private-backend-sentinel"));
    assert!(!output.contains("private prompt body sentinel"));
    assert!(!output.contains("private_tool_name_sentinel"));
    assert!(!output.contains("private tool argument sentinel"));
    assert!(!output.contains("private tool result sentinel"));
    assert!(
        !rows_or_empty(&output).iter().any(|row| {
            row["record_type"] == "provider_prompt" && row["agent_prompt_id"] == "prompt-compaction"
        }),
        "standalone prompt must not duplicate ordinary provider accounting"
    );
    assert!(!output.contains("prompt-terminal-only"));
    let rows = output
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).expect("JSON line"))
        .collect::<Vec<_>>();

    assert_eq!(rows[0]["schema"], "tau.agent_performance");
    assert_eq!(rows[0]["schema_version"], 0);
    assert_eq!(rows[0]["origin_recorded_at_unix_micros"], 1);
    assert_eq!(
        rows[0]["timing_fidelity"],
        "recorded_at_wall_clock_append_invocation_interval"
    );
    assert_eq!(rows[0]["content_included"], false);
    assert_eq!(
        rows[0]
            .as_object()
            .expect("header object")
            .keys()
            .map(String::as_str)
            .collect::<std::collections::BTreeSet<_>>(),
        std::collections::BTreeSet::from([
            "schema",
            "schema_version",
            "record_type",
            "root_agent_id",
            "included_agent_ids",
            "time_unit",
            "timing_fidelity",
            "dispatch_to_first_semantic_fidelity",
            "content_included",
            "origin_recorded_at_unix_micros",
        ])
    );

    let accounted = rows
        .iter()
        .find(|row| row["agent_prompt_id"] == "prompt-accounted")
        .expect("accounted provider prompt");
    assert_eq!(accounted["final_status_disposition"], "challenged");
    assert_eq!(accounted["dispatch_to_first_semantic_us"], 0);
    assert_eq!(accounted["at_us"], 9);
    assert_eq!(accounted["terminal_at_us"], 29);
    assert_eq!(
        rows[0]["origin_recorded_at_unix_micros"]
            .as_u64()
            .expect("absolute origin")
            + accounted["at_us"].as_u64().expect("relative start"),
        10
    );
    assert_eq!(accounted["recorded_at_wall_elapsed_us"], 20);
    assert_eq!(accounted["prompt_sent_tokens"], 1_000);
    assert_eq!(accounted["prompt_cached_tokens"], 1_000);
    assert_eq!(accounted["response_received_tokens"], 25);
    assert_eq!(accounted["estimated_api_cost_picodollars"], 987_654_321);
    let allowed = path_std_collections::BTreeSet::from([
        "record_type",
        "agent_id",
        "agent_prompt_id",
        "final_status_disposition",
        "dispatch_to_first_semantic_us",
        "model",
        "journal_seq",
        "terminal_journal_seq",
        "at_us",
        "terminal_at_us",
        "recorded_at_wall_elapsed_us",
        "terminal_present",
        "prompt_sent_tokens",
        "prompt_cached_tokens",
        "response_received_tokens",
        "estimated_api_cost_picodollars",
    ]);
    assert_eq!(
        accounted
            .as_object()
            .expect("provider-prompt object")
            .keys()
            .map(String::as_str)
            .collect::<std::collections::BTreeSet<_>>(),
        allowed
    );

    let missing = rows
        .iter()
        .find(|row| row["agent_prompt_id"] == "prompt-missing")
        .expect("missing-accounting provider prompt");
    assert!(missing.get("prompt_sent_tokens").is_none());
    assert!(missing.get("dispatch_to_first_semantic_us").is_none());
    assert!(missing.get("estimated_api_cost_picodollars").is_none());
    let zero = rows
        .iter()
        .find(|row| row["agent_prompt_id"] == "prompt-zero")
        .expect("present-zero provider prompt");
    assert_eq!(zero["prompt_sent_tokens"], 0);
    assert_eq!(zero["prompt_cached_tokens"], 0);
    assert_eq!(zero["response_received_tokens"], 0);
    assert_eq!(zero["estimated_api_cost_picodollars"], 0);
    let tool = rows
        .iter()
        .find(|row| {
            row["record_type"] == "tool_call" && row["agent_id"].as_str() == Some("agent-child")
        })
        .expect("content-free tool lifecycle");
    assert_eq!(tool["status"], "completed");
    assert_eq!(tool["cause"]["kind"], "completed");
    assert!(tool.get("journal_seq").is_some());
    assert!(tool.get("terminal_journal_seq").is_some());
    assert!(tool.get("tool").is_none());
    assert!(tool.get("arguments").is_none());
    assert!(tool.get("output").is_none());
    assert_eq!(
        tool.as_object()
            .expect("tool row")
            .keys()
            .map(String::as_str)
            .collect::<path_std_collections::BTreeSet<_>>(),
        path_std_collections::BTreeSet::from([
            "record_type",
            "agent_id",
            "call",
            "journal_seq",
            "dispatch_at_us",
            "status",
            "cause",
            "backgrounded_journal_seq",
            "backgrounded_at_us",
            "terminal_journal_seq",
            "terminal_at_us",
            "dispatch_to_backgrounded_us",
            "backgrounded_to_terminal_us",
            "dispatch_to_terminal_us",
        ])
    );

    let compaction = rows
        .iter()
        .find(|row| row["record_type"] == "standalone_compaction")
        .expect("standalone lifecycle");
    assert_eq!(compaction["compact_prompt_id"], "prompt-compaction");
    assert_eq!(compaction["trigger"], "manual");
    assert_eq!(compaction["status"], "failed");
    assert_eq!(compaction["failure_reason"], "cancelled");
    assert_eq!(compaction["attempt_count"], 2);
    assert_eq!(compaction["attempts"][0]["corrected"], true);
    assert_eq!(compaction["attempts"][0]["usage_known"], true);
    assert_eq!(compaction["attempts"][0]["prompt_sent_tokens"], 100);
    assert_eq!(compaction["attempts"][0]["prompt_cached_tokens"], 40);
    assert_eq!(
        compaction
            .as_object()
            .expect("compaction row")
            .keys()
            .map(String::as_str)
            .collect::<path_std_collections::BTreeSet<_>>(),
        path_std_collections::BTreeSet::from([
            "record_type",
            "agent_id",
            "journal_seq",
            "started_at_us",
            "transaction_id",
            "compact_prompt_id",
            "trigger",
            "status",
            "failure_reason",
            "terminal_journal_seq",
            "terminal_at_us",
            "recorded_at_wall_elapsed_us",
            "attempt_count",
            "attempts",
        ])
    );
    assert_eq!(
        compaction["attempts"][0]
            .as_object()
            .expect("attempt row")
            .keys()
            .map(String::as_str)
            .collect::<path_std_collections::BTreeSet<_>>(),
        path_std_collections::BTreeSet::from([
            "agent_prompt_id",
            "logical_attempt",
            "model",
            "accounting_journal_seq",
            "accounting_at_us",
            "corrected",
            "output",
            "usage_known",
            "prompt_sent_tokens",
            "prompt_cached_tokens",
            "response_received_tokens",
            "estimated_api_cost_picodollars",
        ])
    );

    let root_summary = rows
        .iter()
        .find(|row| {
            row["record_type"] == "agent_summary" && row["agent_id"].as_str() == Some("agent-root")
        })
        .expect("root summary");
    assert_eq!(root_summary["provider_prompt_occurrences"], 3);
    assert_eq!(root_summary["provider_prompt_complete"], 3);
    assert_eq!(root_summary["usage_reported_occurrences"], 2);
    assert_eq!(root_summary["usage_missing_occurrences"], 1);
    assert_eq!(root_summary["cost_reported_occurrences"], 2);
    assert_eq!(root_summary["cost_missing_occurrences"], 1);
    assert_eq!(root_summary["cache_hit_ratio_ppm"], 1_000_000);
    let summary_allowed = path_std_collections::BTreeSet::from([
        "record_type",
        "agent_id",
        "tool_dispatch",
        "active_wait",
        "standalone_compaction",
        "provider_prompt_occurrences",
        "provider_prompt_complete",
        "provider_prompt_incomplete",
        "provider_prompt_elapsed_reported",
        "provider_prompt_recorded_at_wall_elapsed_sum_us",
        "prompt_sent_tokens",
        "prompt_cached_tokens",
        "response_received_tokens",
        "cache_hit_ratio_ppm",
        "estimated_api_cost_picodollars",
        "usage_reported_occurrences",
        "usage_missing_occurrences",
        "cost_reported_occurrences",
        "cost_missing_occurrences",
    ]);
    assert_eq!(
        root_summary
            .as_object()
            .expect("summary object")
            .keys()
            .map(String::as_str)
            .collect::<std::collections::BTreeSet<_>>(),
        summary_allowed
    );

    let child_summary = rows
        .iter()
        .find(|row| {
            row["record_type"] == "agent_summary" && row["agent_id"].as_str() == Some("agent-child")
        })
        .expect("child summary");
    assert_eq!(child_summary["provider_prompt_incomplete"], 1);
    assert_eq!(root_summary["standalone_compaction"]["occurrences"], 1);
    assert_eq!(root_summary["tool_dispatch"]["occurrences"], 0);
    assert_eq!(
        child_summary["tool_dispatch"],
        serde_json::json!({"occurrences":1,"elapsed_reported":1,"recorded_at_wall_elapsed_sum_us":tool["dispatch_to_terminal_us"]})
    );
    assert!(child_summary.get("prompt_sent_tokens").is_none());
}

/// Scalar context export retains creation role, exact clocks and zero/missing
/// ordinary inputs, but never private prompts/responses or standalone
/// accounting.
#[test]
fn agent_context_projection_is_content_free_and_preserves_scalar_evidence() {
    let temp = tempfile::tempdir().expect("tempdir");
    create_trace_agent(
        temp.path(),
        "context-agent",
        tau_proto::AgentCreator::User,
        None,
        1,
    );
    append_trace_prompt(temp.path(), "context-agent", "private context sentinel", 2);
    append_trace_prompt_lifecycle(temp.path(), "context-agent", "ordinary-zero", 3);
    append_trace_provider_terminal(
        temp.path(),
        "context-agent",
        "ordinary-zero",
        4,
        Some(tau_proto::ProviderTokenUsage::default()),
        None,
    );
    append_trace_prompt_lifecycle(temp.path(), "context-agent", "ordinary-missing", 5);
    append_trace_provider_terminal(
        temp.path(),
        "context-agent",
        "ordinary-missing",
        6,
        None,
        None,
    );
    append_trace_compaction_prompt(temp.path(), "context-agent", "prompt-compaction", 7);
    append_trace_compaction_correction(temp.path(), "context-agent", 9);
    append_context_boundary(temp.path(), "context-agent", "boundary-one", 14);
    let output = export_trace(
        temp.path(),
        &AgentId::parse("context-agent").expect("agent"),
        DescendantSelection::RootOnly,
        AgentTraceFormat::AgentContextJsonl,
    )
    .expect("context trace");
    assert!(!output.contains("private context sentinel"));
    assert!(!output.contains("private response"));
    assert!(!output.contains("private replacement sentinel"));
    assert!(!output.contains("prompt-compaction"));
    let rows = rows_or_empty(&output);
    assert_eq!(rows[0]["schema"], "tau.agent_context");
    assert_eq!(rows[0]["content_included"], false);
    assert_eq!(rows[1]["role"], "trace-test");
    assert_eq!(rows[1]["recorded_at_unix_micros"], 1);
    let terminals = rows
        .iter()
        .filter(|row| row["record_type"] == "inference_finished")
        .collect::<Vec<_>>();
    assert_eq!(terminals.len(), 2);
    assert_eq!(terminals[0]["input_tokens"], 0);
    assert!(terminals[1]["input_tokens"].is_null());
    let boundaries = rows
        .iter()
        .filter(|row| row["record_type"] == "compacted")
        .collect::<Vec<_>>();
    assert_eq!(
        boundaries.len(),
        1,
        "accounting and attempts are not boundaries"
    );
    assert_eq!(boundaries[0]["compact_input_tokens"], 200);
    assert_eq!(boundaries[0]["recorded_at_unix_micros"], 14);
    assert_eq!(rows.last().expect("summary")["clock_regressions"], 0);
}

/// Core rejects duplicate ordinary terminals, and scalar projection must keep
/// only the accepted evidence rather than duplicating the attempted accounting.
#[test]
fn agent_context_projection_keeps_only_accepted_terminals() {
    let temp = tempfile::tempdir().expect("tempdir");
    create_trace_agent(
        temp.path(),
        "context-agent",
        tau_proto::AgentCreator::User,
        None,
        1,
    );
    append_trace_prompt_lifecycle(temp.path(), "context-agent", "duplicate", 2);
    append_trace_provider_terminal(temp.path(), "context-agent", "duplicate", 3, None, None);
    assert!(
        try_append_trace_provider_terminal(
            temp.path(),
            "context-agent",
            "duplicate",
            4,
            None,
            None
        )
        .is_err()
    );
    let output = export_trace(
        temp.path(),
        &AgentId::parse("context-agent").expect("agent"),
        DescendantSelection::RootOnly,
        AgentTraceFormat::AgentContextJsonl,
    )
    .expect("accepted trace");
    assert_eq!(
        rows_or_empty(&output)
            .iter()
            .filter(|row| row["record_type"] == "inference_finished")
            .count(),
        1
    );
}

/// Regression detection includes omitted content events, so consumers can
/// reject ambiguous historical cuts even when scalar rows look monotonic.
#[test]
fn agent_context_projection_reports_whole_journal_clock_coverage() {
    let temp = tempfile::tempdir().expect("tempdir");
    create_trace_agent(
        temp.path(),
        "context-agent",
        tau_proto::AgentCreator::User,
        None,
        10,
    );
    append_trace_prompt(temp.path(), "context-agent", "private", 9);
    append_trace_prompt(temp.path(), "context-agent", "private", 5);
    let output = export_trace(
        temp.path(),
        &AgentId::parse("context-agent").expect("agent"),
        DescendantSelection::RootOnly,
        AgentTraceFormat::AgentContextJsonl,
    )
    .expect("context trace");
    let rows = rows_or_empty(&output);
    let summary = rows.last().expect("summary");
    assert_eq!(summary["clock_regressions"], 1);
    assert_eq!(summary["missing_timestamps"], 0);
}

/// Appends a typed successful boundary without exporting replacement content.
fn append_context_boundary(
    agents_dir: &std::path::Path,
    agent_id: &str,
    transaction: &str,
    timestamp: u64,
) {
    let agent_id = AgentId::parse(agent_id).expect("agent");
    let mut store = tau_core::AgentStore::open_fixture(agents_dir).expect("store");
    let head = store
        .load_agent(agent_id.as_str())
        .expect("load")
        .expect("tree")
        .head()
        .map_or(tau_proto::AgentHead::Root, tau_proto::AgentHead::Node);
    store
        .append_agent_event_at(
            agent_id.as_str(),
            None,
            tau_core::AgentEventParent::InheritHead,
            Event::AgentStandaloneCompactionStarted(tau_proto::AgentStandaloneCompactionStarted {
                agent_id: agent_id.clone(),
                transaction_id: tau_proto::CompactionTransactionId::parse(transaction)
                    .expect("transaction"),
                compact_prompt_id: "context-compact".parse().expect("prompt"),
                cut: head,
                resume_through: None,
                model: "provider/model".into(),
                operation: tau_proto::PromptOperation::StandaloneCompaction,
                originator: tau_proto::PromptOriginator::User,
                supersedes: None,
                trigger: tau_proto::StandaloneCompactionTrigger::Manual,
            }),
            tau_proto::UnixMicros::new(timestamp),
        )
        .expect("standalone start");
    store
        .append_agent_event_at(
            agent_id.as_str(),
            None,
            tau_core::AgentEventParent::InheritHead,
            Event::AgentCompacted(tau_proto::AgentCompacted {
                effectiveness: None,
                compaction_input_bytes: None,
                agent_id: agent_id.clone(),
                transaction_id: tau_proto::CompactionTransactionId::parse(transaction)
                    .expect("transaction"),
                cut: head,
                suffix_end: head,
                compact_prompt_id: "context-compact".parse().expect("prompt"),
                model: "provider/model".into(),
                operation: tau_proto::PromptOperation::StandaloneCompaction,
                original_input_tokens: Some(tau_proto::TokenCount::new(200)),
                compaction_output_tokens: Some(tau_proto::TokenCount::new(3)),
                replacement_window: vec![tau_proto::ContextItem::Compaction(
                    tau_proto::OpaqueProviderItem::from_raw_json(
                        r#"{"type":"compaction","encrypted_content":"private replacement sentinel"}"#,
                    )
                    .expect("opaque compaction"),
                )],
            }),
            tau_proto::UnixMicros::new(timestamp),
        )
        .expect("boundary");
}

fn rows_or_empty(output: &str) -> Vec<serde_json::Value> {
    output
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

/// A descendant's earlier append timestamp anchors the entire selected
/// workflow, not just that descendant's rows or the root journal's first
/// record.
#[test]
fn agent_performance_origin_maps_offsets_across_agents() {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = AgentId::parse("agent-root").expect("root id");
    create_trace_agent(
        temp.path(),
        root.as_str(),
        tau_proto::AgentCreator::User,
        None,
        100,
    );
    create_trace_agent(
        temp.path(),
        "agent-child",
        tau_proto::AgentCreator::Agent {
            agent_id: root.clone(),
            session_id: "trace-session"
                .parse::<tau_proto::SessionId>()
                .expect("session id"),
        },
        Some(root.as_str()),
        40,
    );
    append_trace_prompt_lifecycle(temp.path(), root.as_str(), "root-prompt", 110);
    append_trace_prompt_lifecycle(temp.path(), "agent-child", "child-prompt", 50);
    let output = export_trace(
        temp.path(),
        &root,
        DescendantSelection::Include,
        AgentTraceFormat::AgentPerformanceJsonl,
    )
    .expect("performance trace");
    let rows = rows_or_empty(&output);
    let origin = rows[0]["origin_recorded_at_unix_micros"]
        .as_u64()
        .expect("absolute origin");
    assert_eq!(origin, 40);
    for (prompt_id, timestamp) in [("root-prompt", 110), ("child-prompt", 50)] {
        let row = rows
            .iter()
            .find(|row| row["agent_prompt_id"] == prompt_id)
            .expect("prompt row");
        assert_eq!(
            origin + row["at_us"].as_u64().expect("relative time"),
            timestamp
        );
    }
}

/// An all-zero selected journal must not claim a Unix origin or relative time.
#[test]
fn agent_performance_omits_origin_without_available_timestamp() {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = AgentId::parse("agent-root").expect("root id");
    create_trace_agent(
        temp.path(),
        root.as_str(),
        tau_proto::AgentCreator::User,
        None,
        0,
    );
    let output = export_trace(
        temp.path(),
        &root,
        DescendantSelection::RootOnly,
        AgentTraceFormat::AgentPerformanceJsonl,
    )
    .expect("performance trace");
    let rows = rows_or_empty(&output);
    assert_eq!(rows.len(), 2, "header and summary");
    assert!(rows[0].get("origin_recorded_at_unix_micros").is_none());
}

fn performance_prompt_row(start: u64, terminal: u64) -> serde_json::Value {
    let temp = tempfile::tempdir().expect("tempdir");
    create_trace_agent(
        temp.path(),
        "agent-root",
        tau_proto::AgentCreator::User,
        None,
        1,
    );
    append_trace_prompt_lifecycle(temp.path(), "agent-root", "prompt", start);
    append_trace_provider_terminal(temp.path(), "agent-root", "prompt", terminal, None, None);
    let output = export_trace(
        temp.path(),
        &AgentId::parse("agent-root").expect("agent id"),
        DescendantSelection::RootOnly,
        AgentTraceFormat::AgentPerformanceJsonl,
    )
    .expect("performance trace");
    output
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).expect("JSON line"))
        .find(|row| row["record_type"] == "provider_prompt")
        .expect("provider prompt")
}

/// An unavailable start timestamp omits both its relative offset and elapsed
/// interval.
#[test]
fn agent_performance_omits_unavailable_timestamp_interval() {
    let row = performance_prompt_row(0, 10);
    assert!(row.get("at_us").is_none());
    assert!(row.get("recorded_at_wall_elapsed_us").is_none());
}

/// Equal available timestamps preserve a genuine zero elapsed interval.
#[test]
fn agent_performance_reports_valid_zero_elapsed() {
    let row = performance_prompt_row(10, 10);
    assert_eq!(row["recorded_at_wall_elapsed_us"], 0);
}

/// A decreasing wall clock never produces a synthetic elapsed interval.
#[test]
fn agent_performance_omits_decreasing_clock_interval() {
    let row = performance_prompt_row(30, 20);
    assert!(row.get("recorded_at_wall_elapsed_us").is_none());
}

/// Offline trace capture must retain writer synchronization without requesting
/// write access to any existing agent-store artifact.
#[cfg(unix)]
#[test]
fn agent_trace_exports_recursively_read_only_store() {
    let temp = tempfile::tempdir().expect("tempdir");
    let agent_id = AgentId::parse("agent-read-only").expect("agent id");
    create_trace_agent(
        temp.path(),
        agent_id.as_str(),
        tau_proto::AgentCreator::User,
        None,
        10,
    );
    append_trace_prompt(temp.path(), agent_id.as_str(), "immutable snapshot", 11);
    let mut restore = ReadOnlyTreeRestore::make(temp.path()).expect("remove fixture write access");

    let output = export_trace(
        temp.path(),
        &agent_id,
        DescendantSelection::RootOnly,
        AgentTraceFormat::TauJsonl,
    )
    .expect("offline trace from recursively read-only store");

    assert!(
        output.contains("immutable snapshot"),
        "the actual trace path must export the read-only fixture"
    );
    restore.restore().expect("restore fixture permissions");
}

/// Trace preparation rejects a missing root journal without changing the
/// source tree or creating a prepared artifact.
#[test]
fn agent_trace_rejects_missing_journal_without_mutating_source_tree() {
    let temp = tempfile::tempdir().expect("tempdir");
    let before = source_tree_snapshot(temp.path()).expect("snapshot fixture");
    let error = match prepare_agent_trace(
        temp.path(),
        &AgentId::parse("agent-missing").expect("agent id"),
        DescendantSelection::RootOnly,
        AgentTraceFormat::TauJsonl,
    ) {
        Err(error) => error,
        Ok(_) => panic!("missing root journal must be rejected"),
    };
    let InspectError::AgentStore(tau_core::AgentStoreError::JournalMissing { path }) = error else {
        panic!("missing root must report its missing lock journal: {error:?}");
    };
    assert_eq!(path, temp.path().join("agent-missing").join("lock"));
    assert_eq!(
        source_tree_snapshot(temp.path()).expect("snapshot after rejection"),
        before
    );
}

/// Trace preparation reads an active writer's committed checkpoint prefix and
/// leaves its routing lease writable.
#[test]
fn agent_trace_exports_active_writer_without_disrupting_later_writes() {
    let temp = tempfile::tempdir().expect("tempdir");
    let active_id = AgentId::parse("agent-active").expect("agent id");
    let mut active_store = tau_core::AgentStore::open_fixture(temp.path()).expect("agent store");
    active_store
        .append_agent_event(
            active_id.as_str(),
            None,
            Event::AgentStarted(tau_proto::AgentStarted {
                agent_id: active_id.clone(),
                creator: Some(tau_proto::AgentCreator::User),
                parent_agent: None,
                role: "test".to_owned(),
                display_name: None,
                metadata: Vec::new(),
                ephemeral: false,
            }),
        )
        .expect("active creation");

    let output = export_trace(
        temp.path(),
        &active_id,
        DescendantSelection::RootOnly,
        AgentTraceFormat::TauJsonl,
    )
    .expect("active writer trace");
    let rows = output.lines().collect::<Vec<_>>();
    assert_eq!(rows.len(), 2, "header plus complete creation frame");

    active_store
        .append_agent_event(
            active_id.as_str(),
            None,
            Event::AgentDisplayNameSet(tau_proto::AgentDisplayNameSet {
                agent_id: active_id.clone(),
                display_name: "still-routable".to_owned(),
            }),
        )
        .expect("later active write survives tracing");
}

/// Trace preparation selects a complete inactive journal EOF rather than a
/// superseded malformed checkpoint and leaves its durable source tree
/// unchanged.
#[test]
fn agent_trace_uses_complete_eof_over_malformed_checkpoint_without_mutation() {
    let temp = tempfile::tempdir().expect("tempdir");
    let agent_id = AgentId::parse("agent-complete-eof").expect("agent id");
    let mut store = tau_core::AgentStore::open_fixture(temp.path()).expect("agent store");
    store
        .append_agent_event(
            agent_id.as_str(),
            None,
            Event::AgentStarted(tau_proto::AgentStarted {
                agent_id: agent_id.clone(),
                creator: Some(tau_proto::AgentCreator::User),
                parent_agent: None,
                role: "test".to_owned(),
                display_name: None,
                metadata: Vec::new(),
                ephemeral: false,
            }),
        )
        .expect("creation");
    let checkpoint_path = temp.path().join(agent_id.as_str()).join("meta.json");
    let mut checkpoint: serde_json::Value =
        serde_json::from_slice(&path_std_fs::read(&checkpoint_path).expect("checkpoint"))
            .expect("checkpoint JSON");
    checkpoint["journal"]["boundary_blake3_128"] = serde_json::Value::String("0".repeat(32));
    path_std_fs::write(
        &checkpoint_path,
        serde_json::to_vec(&checkpoint).expect("encode checkpoint"),
    )
    .expect("rewrite checkpoint");
    drop(store);

    let before = source_tree_snapshot(temp.path()).expect("snapshot fixture");
    let output = export_trace(
        temp.path(),
        &agent_id,
        DescendantSelection::RootOnly,
        AgentTraceFormat::TauJsonl,
    )
    .expect("complete journal EOF must supersede malformed checkpoint");
    assert!(
        output.contains(agent_id.as_str()),
        "the trace must include the complete journal"
    );
    assert_eq!(
        source_tree_snapshot(temp.path()).expect("snapshot after export"),
        before
    );
}

/// Trace preparation rejects a torn inactive journal suffix without mutating
/// the durable source tree it failed to inspect.
#[test]
fn agent_trace_rejects_torn_suffix_without_mutating_source_tree() {
    let temp = tempfile::tempdir().expect("tempdir");
    let active_id = AgentId::parse("agent-active").expect("agent id");
    create_trace_agent(
        temp.path(),
        active_id.as_str(),
        tau_proto::AgentCreator::User,
        None,
        10,
    );
    let path = temp.path().join(active_id.as_str()).join("events.cbor");
    path_std_fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .expect("journal")
        .write_all(&[1, 2, 3])
        .expect("torn frame");

    let before = source_tree_snapshot(temp.path()).expect("snapshot fixture");
    let error = match prepare_agent_trace(
        temp.path(),
        &active_id,
        DescendantSelection::RootOnly,
        AgentTraceFormat::TauJsonl,
    ) {
        Err(error) => error,
        Ok(_) => panic!("torn journal suffix must be rejected"),
    };
    let InspectError::AgentStore(tau_core::AgentStoreError::Read {
        path: error_path,
        source,
    }) = error
    else {
        panic!("torn suffix must report its journal read error: {error:?}");
    };
    assert_eq!(error_path, path);
    assert_eq!(source.kind(), path_std_io::ErrorKind::UnexpectedEof);
    assert_eq!(
        source_tree_snapshot(temp.path()).expect("snapshot after rejection"),
        before
    );
}

/// Ensures one corrupt journal cannot prevent `session list` from reporting
/// healthy sessions, while preserving a visible typed diagnostic for the
/// corrupt session instead of folding or silently skipping it.
#[test]
fn session_list_isolates_invalid_session_journals() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let sessions_dir = temp_dir.path().join("sessions");
    let mut store = SessionStore::open_fixture(&sessions_dir).expect("session store");
    for (session_id, agent_id) in [("healthy", "agent-good"), ("invalid", "agent-bad")] {
        store
            .append_session_event(
                session_id,
                None,
                Event::SessionAgentLoaded(SessionAgentLoaded {
                    main: false,
                    agent_initialization_id: tau_proto::AgentInitializationId::parse("test-init")
                        .expect("test identifier must be valid"),

                    session_id: SessionId::parse(session_id)
                        .expect("known-safe SessionId must be valid"),
                    agent_id: AgentId::parse(agent_id).expect("agent id"),
                    ephemeral: false,
                }),
            )
            .expect("membership append");
    }
    drop(store);

    let invalid_path = sessions_dir.join("invalid").join("events.cbor");
    write_framed_session_event(
        &invalid_path,
        &tau_core::PersistedSessionEvent {
            seq: tau_core::PersistedSessionEventSeq::new(5),
            source: None,
            event: Event::SessionAgentLoaded(SessionAgentLoaded {
                main: false,
                agent_initialization_id: tau_proto::AgentInitializationId::parse("test-init")
                    .expect("test identifier must be valid"),
                session_id: SessionId::parse("invalid")
                    .expect("known-safe SessionId must be valid"),
                agent_id: AgentId::parse("agent-bad").expect("agent id"),
                ephemeral: false,
            }),
            recorded_at: tau_proto::UnixMicros::new(0),
        },
    );

    let lines = session_list_lines(&sessions_dir).expect("session list");
    let temporary_prefix = temp_dir.path().display().to_string();
    let lines = lines
        .iter()
        .map(|line| line.replace(&temporary_prefix, "<temp>"))
        .collect::<Vec<_>>();
    assert_eq!(
        lines,
        vec![
            "healthy (1 loaded agent(s))".to_owned(),
            format!(
                "invalid (invalid session state: invalid session event sequence in {}: expected 0, got 5)",
                PathBuf::from("<temp>")
                    .join("sessions")
                    .join("invalid")
                    .join("events.cbor")
                    .display()
            ),
        ]
    );
}

/// Ensures exact session inspection loads only the requested journal, so an
/// incompatible unrelated journal cannot hide a healthy target session.
#[test]
fn session_show_ignores_incompatible_unrelated_session_journal() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let sessions_dir = temp_dir.path().join("sessions");
    let mut store = SessionStore::open_fixture(&sessions_dir).expect("session store");
    store
        .append_session_event(
            "target",
            None,
            Event::SessionAgentLoaded(SessionAgentLoaded {
                main: false,
                agent_initialization_id: tau_proto::AgentInitializationId::parse("test-init")
                    .expect("test identifier must be valid"),
                session_id: SessionId::parse("target").expect("known-safe SessionId must be valid"),
                agent_id: AgentId::parse("agent-good").expect("agent id"),
                ephemeral: false,
            }),
        )
        .expect("membership append");
    drop(store);

    write_incompatible_session_journal(&sessions_dir.join("unrelated").join("events.cbor"));

    assert_eq!(
        session_lines(
            &sessions_dir,
            &SessionId::parse("target").expect("known-safe SessionId must be valid"),
        )
        .expect("target session inspection"),
        vec!["1: loaded agent agent-good"]
    );
    assert!(
        session_list_lines(&sessions_dir)
            .expect("session list")
            .iter()
            .any(|line| line.starts_with("unrelated (invalid session state:")),
        "session listing must continue to diagnose the incompatible journal"
    );
}

/// Ensures exact session inspection still rejects an incompatible requested
/// journal instead of treating targeted lazy loading as a compatibility path.
#[test]
fn session_show_rejects_incompatible_requested_session_journal() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let sessions_dir = temp_dir.path().join("sessions");
    let journal_path = sessions_dir.join("target").join("events.cbor");
    write_incompatible_session_journal(&journal_path);

    let error = session_lines(
        &sessions_dir,
        &SessionId::parse("target").expect("known-safe SessionId must be valid"),
    )
    .expect_err("requested incompatible session must fail");
    assert!(matches!(
        error,
        InspectError::SessionStore(tau_core::SessionStoreError::Decode { path, .. })
            if path == journal_path
    ));
}

/// Writes one deliberately framed session record, keeping corruption fixtures
/// independent from the serializer's incidental map-key ordering.
fn write_framed_session_event(path: &std::path::Path, event: &tau_core::PersistedSessionEvent) {
    let mut payload = Vec::new();
    ciborium::into_writer(event, &mut payload).expect("encode session fixture");
    let length = u64::try_from(payload.len()).expect("fixture payload length fits u64");
    let mut frame = length.to_le_bytes().to_vec();
    frame.extend(payload);
    path_std_fs::write(path, frame).expect("write framed session fixture");
}

/// Writes a framed but semantically incompatible session record at `path`.
fn write_incompatible_session_journal(path: &std::path::Path) {
    path_std_fs::create_dir_all(path.parent().expect("journal parent")).expect("session directory");
    let mut payload = Vec::new();
    ciborium::into_writer(&serde_json::json!({"future_schema":99}), &mut payload)
        .expect("encode incompatible fixture");
    let mut frame = u64::try_from(payload.len())
        .expect("fixture payload length fits u64")
        .to_le_bytes()
        .to_vec();
    frame.extend(payload);
    path_std_fs::write(path, frame).expect("write incompatible session fixture");
}
/// Offline cache reports preserve accepted accounting while excluding private
/// terminal bodies, raw IDs, and provider reports from completion counts.
#[test]
fn cache_report_projects_only_canonical_facts_and_preserves_unknowns() {
    let root = tempfile::tempdir().expect("state root");
    let agents = root.path().join("agents");
    create_trace_agent(
        &agents,
        "cache-agent",
        tau_proto::AgentCreator::User,
        None,
        1,
    );
    append_trace_prompt_lifecycle(&agents, "cache-agent", "cache-prompt", 2);
    append_trace_provider_terminal(
        &agents,
        "cache-agent",
        "cache-prompt",
        3,
        Some(tau_proto::ProviderTokenUsage {
            model: Some("provider/model".into()),
            prompt_sent_tokens: 100,
            prompt_cached_tokens: 25,
            prompt_cache_read_ceiling_tokens: None,
            cache: None,
            response_received_tokens: 10,
        }),
        Some(123),
    );
    let mut options = crate::CacheOptions {
        state_dir: root.path().into(),
        scope: crate::CacheScope::Agent {
            agent_id: "cache-agent".parse().expect("agent id"),
            include_descendants: false,
        },
        prompt: None,
        selection: Default::default(),
        view: crate::CacheView::Summary,
        limits: Default::default(),
        producer_build: "fixture".into(),
        index: None,
    };
    let report = crate::read_cache_report(&options).expect("cache report");
    assert!(report.is_partial());
    let mut bytes = Vec::new();
    report.write_jsonl(&mut bytes).expect("write report");
    let text = String::from_utf8(bytes).expect("UTF-8 report");
    assert!(!text.contains("private response"));
    assert!(!text.contains("private provider error"));
    assert!(!text.contains("private.example"));
    assert!(!text.contains("base_url"));
    let rows = text
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).expect("JSON row"))
        .collect::<Vec<_>>();
    let header = rows
        .iter()
        .find(|row| row["record_kind"] == "header")
        .expect("report header");
    assert_eq!(
        header["derived"]["cache_diagnostic_support"],
        serde_json::json!({
            "codex_inference": "metadata",
            "public_responses_inference": "metadata",
            "chat_completions_inference": "metadata",
            "other_adapters": "unavailable",
            "codex_standalone_compaction": "metadata",
            "public_responses_standalone_compaction": "metadata",
            "chat_completions_standalone_compaction": "metadata",
            "other_standalone_compaction": "unavailable",
            "codex_cache_refresh_backend": "metadata",
            "cache_refresh_backend_continuity": "metadata",
            "cache_refresh_owner_outcome": "unavailable",
            "raw_attribution": "unavailable"
        })
    );
    let responses = rows
        .iter()
        .filter(|row| row["record_kind"] == "canonical_response")
        .collect::<Vec<_>>();
    assert_eq!(responses.len(), 1);
    let row = responses[0];
    assert_eq!(row["canonical"]["input_tokens"], 100);
    assert_eq!(row["canonical"]["read_tokens"], 25);
    assert_eq!(row["derived"]["metrics"]["non_read_input"], 75);
    assert!(row["derived"]["metrics"]["eligibility_utilization"].is_null());
    assert_eq!(row["derived"]["residency_miss"], "unknown");
    assert!(row["reported"].is_null());
    assert_eq!(
        rows.last().expect("summary")["canonical"]["response_count"],
        1
    );

    for (range, selected) in [
        (crate::CacheTimeRange::Empty, 0),
        (
            crate::CacheTimeRange::Inclusive {
                since: Some(3),
                until: Some(3),
            },
            1,
        ),
    ] {
        options.selection.time_range = range;
        let report = crate::read_cache_report(&options).expect("report for valid range");
        let mut bytes = Vec::new();
        report.write_jsonl(&mut bytes).expect("write report");
        let rows = std::str::from_utf8(&bytes)
            .expect("UTF-8 report")
            .lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).expect("JSON row"))
            .collect::<Vec<_>>();
        assert_eq!(
            rows[0]["derived"]["selection"]["time_range_empty"],
            selected == 0
        );
        assert_eq!(
            rows.last().expect("summary")["canonical"]["response_count"],
            selected
        );
    }

    options.selection.time_range = crate::CacheTimeRange::Inclusive {
        since: Some(4),
        until: Some(3),
    };
    assert!(crate::read_cache_report(&options).is_err());
}

/// Session membership structural failures report unavailable partial evidence,
/// preserving the entire source tree rather than repairing the selected
/// journal.
#[test]
fn cache_session_membership_corruption_is_partial_and_read_only() {
    let root = tempfile::tempdir().expect("state root");
    let directory = root.path().join("sessions/cache-session");
    path_std_fs::create_dir_all(&directory).expect("session directory");
    let path = directory.join("events.cbor");
    let options = cache_session_options(root.path());
    for case in ["truncated", "invalid_sequence", "invalid_event"] {
        match case {
            "truncated" => path_std_fs::write(&path, [1, 2, 3]).expect("torn length prefix"),
            "invalid_sequence" => write_framed_session_event(
                &path,
                &tau_core::PersistedSessionEvent {
                    seq: tau_core::PersistedSessionEventSeq::new(9),
                    source: None,
                    event: Event::SessionAgentLoaded(SessionAgentLoaded {
                        main: false,
                        session_id: "cache-session".parse().expect("session"),
                        agent_id: "cache-agent".parse().expect("agent"),
                        agent_initialization_id: "init".parse().expect("init"),
                        ephemeral: false,
                    }),
                    recorded_at: tau_proto::UnixMicros::new(0),
                },
            ),
            _ => write_framed_session_event(
                &path,
                &tau_core::PersistedSessionEvent {
                    seq: tau_core::PersistedSessionEventSeq::new(0),
                    source: None,
                    event: Event::AgentStarted(tau_proto::AgentStarted {
                        agent_id: "cache-agent".parse().expect("agent"),
                        creator: Some(tau_proto::AgentCreator::User),
                        parent_agent: None,
                        role: "test".into(),
                        display_name: None,
                        metadata: Vec::new(),
                        ephemeral: false,
                    }),
                    recorded_at: tau_proto::UnixMicros::new(0),
                },
            ),
        }
        let before = source_tree_snapshot(root.path()).expect("before inspection");
        let report = crate::read_cache_report(&options).expect("partial report");
        assert!(report.is_partial(), "{case}");
        let mut output = Vec::new();
        report.write_jsonl(&mut output).expect("report");
        let text = String::from_utf8(output).expect("UTF-8 report");
        assert!(
            text.contains("session_membership_corrupt_or_unavailable"),
            "{case}: {text}"
        );
        assert!(
            text.contains("\"snapshot_inspected\":false"),
            "{case}: {text}"
        );
        assert_eq!(
            source_tree_snapshot(root.path()).expect("after inspection"),
            before,
            "{case}"
        );
    }
    path_std_fs::remove_file(&path).expect("remove fixture journal");
    let before = source_tree_snapshot(root.path()).expect("before absent inspection");
    assert!(
        crate::read_cache_report(&options)
            .expect("missing-source report")
            .is_partial()
    );
    assert_eq!(
        source_tree_snapshot(root.path()).expect("after absent inspection"),
        before
    );
}

/// An incompatible typed session envelope fails rather than claiming an empty
/// successfully inspected session; the source bytes remain untouched.
#[test]
fn cache_session_semantic_decode_skew_is_rejected_without_mutation() {
    let root = tempfile::tempdir().expect("state root");
    let directory = root.path().join("sessions/cache-session");
    path_std_fs::create_dir_all(&directory).expect("session directory");
    let mut payload = Vec::new();
    ciborium::into_writer(&serde_json::json!({"future_schema":99}), &mut payload)
        .expect("skew payload");
    let mut bytes = (payload.len() as u64).to_le_bytes().to_vec();
    bytes.extend(payload);
    path_std_fs::write(directory.join("events.cbor"), &bytes).expect("skew fixture");
    let before = source_tree_snapshot(root.path()).expect("before inspection");
    assert!(matches!(
        crate::read_cache_report(&cache_session_options(root.path())),
        Err(crate::InspectError::SessionStore(
            tau_core::SessionStoreError::Decode { .. }
        ))
    ));
    assert_eq!(
        source_tree_snapshot(root.path()).expect("after inspection"),
        before
    );
}

/// Selects a synthetic membership journal without depending on process
/// configuration.
fn cache_session_options(root: &std::path::Path) -> crate::CacheOptions {
    crate::CacheOptions {
        state_dir: root.into(),
        scope: crate::CacheScope::Session("cache-session".parse().expect("session")),
        prompt: None,
        selection: Default::default(),
        view: crate::CacheView::Summary,
        limits: Default::default(),
        producer_build: "fixture".into(),
        index: None,
    }
}

/// A legacy agent has no project stamp. Its typed prompt start still proves
/// local ownership; neither an all-project grant nor the target ID proves more.
#[test]
fn trace_export_legacy_performance_is_local_and_bounded() {
    let td = tempfile::tempdir().expect("state");
    let id = AgentId::parse("legacy").expect("agent id");
    create_trace_agent(
        td.path(),
        id.as_str(),
        tau_proto::AgentCreator::User,
        None,
        1,
    );
    append_trace_prompt(td.path(), id.as_str(), "unexportable user body", 1);
    append_trace_prompt_lifecycle(td.path(), id.as_str(), "my-prompt", 3);
    let policy = AgentTraceExportPolicy {
        allow_project_roots: Some(vec![
            tau_config::inter_session_policy::ProjectRootGlob::new("/**".into())
                .expect("absolute glob"),
        ]),
        ..Default::default()
    };
    let export = |session: &str, limit| {
        scoped_agent_trace(
            td.path(),
            &id,
            &session.parse().expect("session id"),
            policy.for_reader(Path::new("/reader")),
            ScopedTraceFormat::Performance,
            limit,
        )
    };
    assert!(export("other", usize::MAX).is_err());
    let trace = export("trace-session", usize::MAX).expect("local performance trace");
    assert!(!trace.truncated);
    assert_eq!(trace.selected_records, 1);
    let text = std::str::from_utf8(&trace.bytes).expect("UTF-8 JSONL");
    assert!(text.contains("my-prompt"));
    assert!(!text.contains("unexportable"));
    let size = text.lines().next().expect("header line").len() + 1;
    let short = export("trace-session", size).expect("bounded performance trace");
    assert_eq!(short.bytes, trace.bytes[..size]);
    assert!(short.truncated);
}

/// Skip both an oversized argument before conversion and a small CBOR argument
/// whose JSON escapes exceed the line cap, preserving the next complete call.
#[test]
fn trace_export_keeps_complete_calls_after_oversized_rows() {
    let td = tempfile::tempdir().expect("store");
    let id = AgentId::parse("worker").expect("agent id");
    create_trace_agent(
        td.path(),
        id.as_str(),
        tau_proto::AgentCreator::User,
        None,
        1,
    );
    append_trace_prompt_lifecycle(td.path(), id.as_str(), "prompt-background", 2);
    append_background_tool_calls(
        td.path(),
        id.as_str(),
        &[
            ("large", "first", &"x".repeat(40 * 1024)),
            ("escaped", "second", &"\0".repeat(8 * 1024)),
            ("normal", "third", "inspect this argument"),
        ],
    );
    let trace = scoped_agent_trace(
        td.path(),
        &id,
        &"trace-session".parse().expect("session"),
        AgentTraceExportPolicy::default().for_reader(Path::new("/reader")),
        ScopedTraceFormat::Tools,
        usize::MAX,
    )
    .expect("bounded tools trace");
    let rows = std::str::from_utf8(&trace.bytes)
        .expect("UTF-8")
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).expect("complete JSON row"))
        .collect::<Vec<_>>();
    assert!(trace.truncated);
    let calls = rows
        .iter()
        .filter(|row| row["record_type"] == "call")
        .collect::<Vec<_>>();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0]["arguments"], "inspect this argument");
    assert_eq!(calls[0]["output"], "result-normal");
}
