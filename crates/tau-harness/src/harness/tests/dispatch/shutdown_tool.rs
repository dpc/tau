//! Agent shutdown through canonical publication, teardown, and cold replay.

use super::super::lifecycle::{connect_socket_ui, seed_restored_compaction_checkpoint};
use super::*;
use crate::event::ShutdownCause;

const CALL: &str = "finish-session";

fn set_shutdown_grant(h: &mut Harness, enabled: bool) {
    let role = h
        .config
        .available_roles
        .get_mut(&h.config.selected_role)
        .expect("selected role");
    let name = ToolName::new("shutdown");
    role.enable_tools.retain(|tool| tool != &name);
    if enabled {
        role.enable_tools.push(name);
    }
}

fn start_prompt(h: &mut Harness) -> AgentPromptCreated {
    let cid = ensure_test_user_agent(h);
    h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("finish the session".to_owned()))
        .expect("dispatch test prompt");
    read_nth_prompt_created(h, 0)
}

/// The default surface omits shutdown, and neither a stale role grant nor
/// invalid arguments may trigger the lifecycle effect.
#[test]
fn shutdown_denies_default_stale_role_and_invalid_arguments() {
    for (advertised, granted, arguments, diagnostic) in [
        (false, false, CborValue::Map(Vec::new()), None),
        (
            true,
            false,
            CborValue::Map(Vec::new()),
            Some("The current role does not enable `shutdown`."),
        ),
        (
            true,
            true,
            tau_proto::json_to_cbor(&serde_json::json!({"session": "other"})),
            Some("invalid arguments for tool `shutdown`: unexpected argument(s): `session`"),
        ),
    ] {
        let td = TempDir::new().expect("tempdir");
        let mut h = quiet_provider_harness(td.path()).expect("harness");
        super::codemode_policy::enable_exclusive_codemode(&mut h);
        if advertised {
            set_shutdown_grant(&mut h, true);
        }
        let prompt = start_prompt(&mut h);
        let shutdown = ToolName::new("shutdown");
        assert_eq!(
            prompt.tools.iter().any(|tool| tool.name == shutdown),
            advertised,
            "provider-facing shutdown advertisement"
        );
        assert_eq!(
            h.resolve_enabled_tool_spec_for_prompt(&shutdown, &prompt.agent_prompt_id)
                .is_some(),
            advertised
        );
        set_shutdown_grant(&mut h, granted);
        h.handle_provider_response_finished(provider_tool_response(
            &prompt, CALL, "shutdown", arguments,
        ))
        .expect("settle rejected call");
        assert!(!h.ui_runtime.shutdown_requested);
        let errors = event_log_events(&h)
            .into_iter()
            .filter_map(|event| match event {
                Event::ProviderToolError(error) if error.call_id.as_str() == CALL => {
                    Some(error.message)
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        assert!(
            matches!(errors.as_slice(), [error] if diagnostic.is_none_or(|message| error.starts_with(message))),
            "unexpected error for advertised={advertised}, granted={granted}: {errors:?}"
        );
        h.shutdown().expect("cleanup");
    }
}

/// Deferring and rejecting the terminal cannot select teardown early. Its
/// retained retry commits once, then the real shutdown flushes that success.
/// Cold resume uses the result without executing the tool again.
#[test]
fn shutdown_waits_for_committed_success_and_cold_resume_does_not_repeat_it() {
    let td = TempDir::new().expect("tempdir");
    let state = td.path().join("state");
    let mut h = quiet_provider_harness(&state).expect("harness");
    super::codemode_policy::enable_exclusive_codemode(&mut h);
    set_shutdown_grant(&mut h, true);
    let prompt = start_prompt(&mut h);
    let (ui_id, mut ui) = connect_socket_ui(&mut h);
    let (_, mut passive_ui) = connect_socket_ui(&mut h);
    h.runtime_io
        .bus
        .set_subscriptions(
            &ui_id,
            Vec::new(),
            vec![EventSelector::Exact(tau_proto::EventName::SESSION_SHUTDOWN)],
        )
        .expect("subscribe to shutdown");
    park_shutdown_result(&mut h, &prompt);
    assert!(!h.ui_runtime.shutdown_requested);
    reject_next_semantic_admission(&h);
    release_intercepted_result(&mut h);
    assert!(!h.ui_runtime.shutdown_requested);
    assert!(!event_log_contains_any_source(&h, is_shutdown_result));

    h.session_runtime
        .persistence_owner
        .as_ref()
        .expect("persistence owner")
        .signal_capacity_ready_for_test();
    h.handle_runtime_event(
        HarnessEvent::Command(HarnessCommand::SemanticPersistenceProgress),
        &mut 0,
    )
    .expect("retry exact terminal");
    assert!(h.agent_shutdown_requested());
    h.run_event_loop(None).expect("serve loop exits");
    h.shutdown().expect("canonical shutdown");
    assert_ui_shutdown(&mut ui, true);
    assert_ui_shutdown(&mut passive_ui, false);
    assert_shutdown_preceded_by_result(&h);
    drop(h);
    wait_for_session_unlock(&state, "s1");
    assert_cold_resume(&state, &prompt);
}

/// The interceptor reply may commit an already admitted second agent's input,
/// but must not start inference for it after selecting teardown.
#[test]
fn shutdown_commit_stops_publish_idle_inference_for_other_agents() {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path()).expect("harness");
    set_shutdown_grant(&mut h, true);
    let prompt = start_prompt(&mut h);
    let other = h.create_durable_user_agent(
        h.session_runtime.current_session_id.clone(),
        &h.config.selected_role.clone(),
    );
    let other_id = durable_agent_id_for_conversation(&h, &other);
    finish_test_agent_context_wait(&mut h, &other_id);
    park_shutdown_result(&mut h, &prompt);
    h.dispatch_prompt_for_agent(
        &other,
        PendingPrompt::user("other agent's input".to_owned()),
    )
    .expect("admit second agent's input during interception");

    release_intercepted_result(&mut h);
    assert!(h.agent_shutdown_requested());
    assert!(event_log_contains_any_source(&h, |event| matches!(
        event,
        Event::AgentPromptSubmitted(submitted) if submitted.agent_id == other_id
    )));
    assert!(!event_log_contains_any_source(&h, |event| matches!(
        event,
        Event::AgentPromptCreated(created) if created.agent_id == other_id
    )));
    h.shutdown().expect("cleanup");
}

/// The checkpoint retry was allowed to enqueue while the shutdown outcome was
/// pending. Precommit authority must still keep it out of the journal so it can
/// resume on reopen rather than look like a possibly dispatched request.
#[test]
fn shutdown_commit_rejects_a_checkpoint_queued_behind_the_result() {
    let td = TempDir::new().expect("tempdir");
    let state = td.path().join("state");
    let mut h = quiet_provider_harness(&state).expect("harness");
    set_shutdown_grant(&mut h, true);
    let prompt = start_prompt(&mut h);
    let other = h.create_durable_user_agent(
        h.session_runtime.current_session_id.clone(),
        &h.config.selected_role.clone(),
    );
    let (other_id, transaction, owed_prompt, _) =
        seed_restored_compaction_checkpoint(&mut h, &other, &"test/model".into(), "ct-peer");
    park_shutdown_result(&mut h, &prompt);
    h.retry_standalone_inference_checkpoint(&other);
    assert!(
        h.prompt_coordination
            .compaction_runtime
            .enqueued_inference_checkpoints
            .contains(&(other_id.clone(), transaction))
    );
    release_intercepted_result(&mut h);
    assert!(h.agent_shutdown_requested());
    assert!(!event_log_contains_any_source(&h, |event| matches!(
        event,
        Event::AgentInferenceDispatchStarted(started) if started.agent_prompt_id == owed_prompt
    )));
    h.shutdown().expect("cleanup");
    drop(h);
    wait_for_session_unlock(&state, "s1");

    let mut resumed =
        quiet_provider_harness_with_start_reason(&state, tau_proto::SessionStartReason::Resume)
            .expect("resume");
    assert!(event_log_contains_any_source(&resumed, |event| matches!(
        event,
        Event::AgentPromptCreated(created) if created.agent_id == other_id
    )));
    resumed.shutdown().expect("cleanup");
}

fn park_shutdown_result(h: &mut Harness, prompt: &AgentPromptCreated) {
    intercept_shutdown_result(h);
    h.handle_provider_response_finished(provider_tool_response(
        prompt,
        CALL,
        "shutdown",
        CborValue::Map(Vec::new()),
    ))
    .expect("park successful terminal");
}

fn intercept_shutdown_result(h: &mut Harness) {
    connect_test_tool(h, "shutdown-interceptor");
    h.handle_extension_event(
        "shutdown-interceptor",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(
                tau_proto::EventName::PROVIDER_TOOL_RESULT,
            )],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("intercept terminal");
}

fn release_intercepted_result(h: &mut Harness) {
    h.handle_extension_event(
        "shutdown-interceptor",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(None),
        })),
    )
    .expect("settle terminal admission");
}

fn assert_ui_shutdown(
    reader: &mut tau_proto::HarnessOutputReader<impl std::io::Read>,
    subscribed: bool,
) {
    assert!(matches!(
        reader.read_message().expect("quit disposition"),
        Some(HarnessOutputMessage::UiQuitDispositionChanged(changed))
            if changed.disposition == tau_proto::UiQuitDisposition::Terminating
    ));
    if subscribed {
        let message = reader
            .read_message()
            .expect("read shutdown")
            .expect("shutdown frame");
        assert!(matches!(
            peel_inner_event(&message),
            Some(Event::SessionShutdown(shutdown)) if shutdown.session_id.as_str() == "s1"
        ));
    }
    assert!(matches!(
        reader.read_message().expect("read disconnect"),
        Some(HarnessOutputMessage::Disconnect(disconnect))
            if disconnect.reason.as_deref() == Some("session is shutting down: agent tool request")
    ));
    assert!(reader.read_message().expect("read EOF").is_none());
}

fn assert_shutdown_preceded_by_result(h: &Harness) {
    let events = event_log_events(h);
    let result_index = events
        .iter()
        .position(is_shutdown_result)
        .expect("result before shutdown");
    assert_eq!(
        events
            .iter()
            .filter(|event| is_shutdown_result(event))
            .count(),
        1
    );
    let [shutdown_index] = events
        .iter()
        .enumerate()
        .filter_map(|(index, event)| matches!(event, Event::SessionShutdown(_)).then_some(index))
        .collect::<Vec<_>>()[..]
    else {
        panic!("expected exactly one session shutdown");
    };
    assert!(result_index < shutdown_index);
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, Event::AgentPromptCreated(_)))
            .count(),
        1,
        "do not start the continuation before exit"
    );
}

fn assert_cold_resume(state: &Path, prompt: &AgentPromptCreated) {
    let mut resumed =
        quiet_provider_harness_with_start_reason(state, tau_proto::SessionStartReason::Resume)
            .expect("resume");
    assert!(!resumed.ui_runtime.shutdown_requested);
    assert!(!event_log_contains_any_source(&resumed, |event| matches!(
        event,
        Event::ToolStarted(started) if started.call_id.as_str() == CALL
    )));
    let journal = resumed
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(prompt.agent_id.as_str())
        .expect("restored journal");
    assert_eq!(
        journal
            .iter()
            .filter(|record| is_shutdown_result(&record.event))
            .count(),
        1
    );
    assert!(!journal.iter().any(|record| matches!(
        &record.event,
        Event::ProviderToolError(error) if error.call_id.as_str() == CALL
    )));
    let continuation = read_nth_prompt_created(&resumed, 0);
    assert_eq!(continuation.agent_id, prompt.agent_id);
    assert_ne!(continuation.agent_prompt_id, prompt.agent_prompt_id);
    let results = continuation
        .context
        .flatten_iter()
        .filter_map(|item| match item {
            ContextItem::ToolResult(result) if result.call_id.as_str() == CALL => Some(result),
            _ => None,
        })
        .collect::<Vec<_>>();
    let [result] = results.as_slice() else {
        panic!("expected exactly one shutdown result in the continuation, got {results:?}");
    };
    assert_eq!(result.status, tau_proto::ToolResultStatus::Success);
    assert_eq!(result.render_provider_text(), "Session shutdown requested.");
    resumed.shutdown().expect("cleanup");
}

fn is_shutdown_result(event: &Event) -> bool {
    matches!(event, Event::ProviderToolResult(result)
        if result.call_id.as_str() == CALL
            && matches!(&result.result, CborValue::Text(text) if text == "Session shutdown requested."))
}

/// Recall may finish after the checkpoint but before another agent's shutdown
/// commits. The checkpoint must survive for interrupted retry, without a send.
#[test]
fn shutdown_commit_stops_materialization_queued_by_recall() {
    use super::super::compaction_recall::{compact, completion};
    let td = TempDir::new().expect("state");
    let mut h = quiet_provider_harness(td.path()).expect("start");
    set_shutdown_grant(&mut h, true);
    let (cid, compact_prompt) = compact(&mut h);
    let id = h.parked_recall_prompt_id(&cid).expect("parked").clone();
    let done = completion(&mut h);
    let other = h.create_durable_user_agent(
        h.session_runtime.current_session_id.clone(),
        &h.config.selected_role.clone(),
    );
    let other_id = durable_agent_id_for_conversation(&h, &other);
    finish_test_agent_context_wait(&mut h, &other_id);
    h.dispatch_prompt_for_agent(&other, PendingPrompt::user("finish".into()))
        .expect("dispatch");
    let shutdown = read_nth_prompt_created(&h, 2);
    park_shutdown_result(&mut h, &shutdown);
    h.handle_harness_command(HarnessCommand::RecallCompleted(done))
        .expect("recall");
    assert!(h.runtime_io.publication.deferred.iter().any(
        |p| matches!(p.event(), Event::AgentPromptStarted(start) if start.agent_prompt_id == id)
    ));
    release_intercepted_result(&mut h);
    assert!(h.agent_shutdown_requested());
    assert!(!event_log_contains_any_source(&h, |event| match event {
        Event::AgentPromptStarted(start) => start.agent_prompt_id == id,
        Event::AgentPromptCreated(created) => created.agent_prompt_id == id,
        Event::ProviderResponseFinished(response) => response.agent_prompt_id == id,
        _ => false,
    }));
    h.shutdown().expect("stop");
    drop(h);
    wait_for_session_unlock(td.path(), "s1");
    let mut resumed =
        quiet_provider_harness_with_start_reason(td.path(), tau_proto::SessionStartReason::Resume)
            .expect("resume");
    let journal = resumed
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(compact_prompt.agent_id.as_str())
        .expect("journal");
    assert_eq!(
        journal
            .iter()
            .filter(|r| matches!(
                &r.event,
                Event::ProviderResponseFinished(response)
                    if response.agent_prompt_id == id && response.interrupted_retry
            ))
            .count(),
        1
    );
    assert_eq!(
        event_log_count(
            &resumed,
            |event| matches!(event, Event::AgentPromptCreated(created) if created.agent_id == compact_prompt.agent_id && created.agent_prompt_id != id)
        ),
        1
    );
    resumed.shutdown().expect("cleanup");
}

/// A sibling already running can settle, but starts queued behind shutdown
/// must reach neither the internal handler nor the extension.
#[test]
fn shutdown_commit_stops_deferred_sibling_launches() {
    let td = TempDir::new().expect("state");
    let mut h = quiet_provider_harness(td.path()).expect("start");
    set_shutdown_grant(&mut h, true);
    let frames =
        connect_ready_configured_extension(&mut h, "owner", "owner", tau_proto::ClientKind::Tool);
    h.tool_routing.registry.register(
        &crate::test_connection_id("owner"),
        shared_test_tool_spec("slow"),
    );
    let prompt = start_prompt(&mut h);
    intercept_shutdown_result(&mut h);
    let call = |id, name| provider_tool_response(&prompt, id, name, CborValue::Map(Vec::new()));
    let mut response = call("running", "slow");
    for (id, name) in [
        (CALL, "shutdown"),
        ("internal", "shutdown"),
        ("external", "slow"),
    ] {
        response.output_items.extend(call(id, name).output_items);
    }
    h.handle_provider_response_finished(response)
        .expect("tool calls");
    for id in ["internal", "external"] {
        assert!(
            h.runtime_io.publication.deferred.iter().any(
                |p| matches!(p.event(), Event::ToolStarted(start) if start.call_id.as_str() == id)
            ),
            "{id}"
        );
    }
    h.handle_extension_event(
        "owner",
        TestProtocolItem::Event(Event::ToolResultReported(final_tool_result(
            "running", "slow", "done",
        ))),
    )
    .expect("late result");
    release_intercepted_result(&mut h);
    assert!(h.agent_shutdown_requested());
    // The same interceptor now holds the running sibling's result.
    release_intercepted_result(&mut h);
    assert!(event_log_contains_any_source(&h, |event| matches!(
        event, Event::ProviderToolResult(result) if result.call_id.as_str() == "running"
    )));
    assert!(!event_log_contains_any_source(&h, |event| match event {
        Event::ToolRequest(request) => matches!(request.call_id.as_str(), "internal" | "external"),
        Event::ToolStarted(start) => matches!(start.call_id.as_str(), "internal" | "external"),
        Event::ProviderToolError(error) => error.call_id.as_str() == "internal",
        _ => false,
    }));
    assert_eq!(
        frames
            .lock()
            .expect("tool frames")
            .iter()
            .filter_map(|frame| match peel_inner_event(&frame.frame) {
                Some(Event::ToolStarted(start)) => Some(start.call_id.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>(),
        ["running", CALL]
    );
    h.shutdown().expect("stop");
    assert_shutdown_preceded_by_result(&h);
    drop(h);
    wait_for_session_unlock(td.path(), "s1");
    let mut resumed =
        quiet_provider_harness_with_start_reason(td.path(), tau_proto::SessionStartReason::Resume)
            .expect("resume");
    let journal = resumed
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(prompt.agent_id.as_str())
        .expect("journal");
    for id in ["internal", "external"] {
        assert_eq!(
            journal.iter().filter(|r| matches!(
                &r.event,
                Event::ProviderToolError(error)
                    if error.call_id.as_str() == id && error.message.contains("interrupted due to session restart")
            )).count(),
            1
        );
    }
    assert_eq!(
        journal
            .iter()
            .filter(|r| matches!(
                &r.event,
                Event::ProviderToolResult(result) if result.call_id.as_str() == "running"
            ))
            .count(),
        1
    );
    assert_eq!(
        journal
            .iter()
            .filter(|r| is_shutdown_result(&r.event))
            .count(),
        1
    );
    assert_eq!(
        event_log_count(&resumed, |event| matches!(
            event,
            Event::AgentPromptCreated(_)
        )),
        1
    );
    assert!(!resumed.ui_runtime.shutdown_requested);
    resumed.shutdown().expect("cleanup");
}

/// Exercise the other half of prompt dispatch: start already committed,
/// delivery still awaiting interception when teardown wins.
#[test]
fn shutdown_stops_parked_delivery_after_prompt_start() {
    let td = TempDir::new().expect("state");
    let mut h = quiet_provider_harness(td.path()).expect("start");
    let cid = ensure_test_user_agent(&mut h);
    connect_test_tool(&mut h, "delivery");
    h.handle_extension_event(
        "delivery",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(
                tau_proto::EventName::AGENT_PROMPT_CREATED,
            )],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("intercept delivery");
    h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("ordinary".into()))
        .expect("dispatch");
    let pending = h
        .runtime_io
        .publication
        .pending_intercept
        .as_ref()
        .expect("parked");
    let Event::AgentPromptCreated(prompt) = &pending.event else {
        panic!("expected delivery");
    };
    let id = prompt.agent_prompt_id.clone();
    assert!(event_log_contains_any_source(
        &h,
        |event| matches!(event, Event::AgentPromptStarted(start) if start.agent_prompt_id == id)
    ));
    h.request_canonical_shutdown(ShutdownCause::AgentToolRequest);
    h.handle_extension_event(
        "delivery",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(None),
        })),
    )
    .expect("release delivery");
    assert!(!event_log_contains_any_source(&h, |event| matches!(
        event,
        Event::AgentPromptCreated(_) | Event::ProviderResponseFinished(_)
    )));
    assert!(
        !h.prompt_coordination
            .prompt_runtime
            .agents
            .contains_key(&id)
    );
    h.shutdown().expect("cleanup");
}
