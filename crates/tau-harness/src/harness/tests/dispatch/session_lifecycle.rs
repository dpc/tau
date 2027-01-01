//! Tests for session lifecycle behavior.

use fs2::FileExt as _;

use super::*;
use crate::harness::session_runtime::restored_background_tool_call_error_message;

/// Inline completions must keep the whole restore prefix ordered without
/// recursively publishing one frame per repaired call.
#[test]
fn many_restore_notices_precede_one_user_turn() {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path()).expect("harness");
    let cid = ensure_test_user_agent(&mut h);
    let id = durable_agent_id_for_conversation(&h, &cid);
    for i in 0..64 {
        h.queue_background_repair_notice(&cid, &format!("repair-{i}").into());
    }
    h.submit_prompt_to_agent(
        h.session_runtime.current_session_id.clone(),
        id.as_str(),
        "resume work".to_owned(),
    )
    .expect("submit resume prompt");
    let prompt = read_nth_prompt_created(&h, 0);
    let context = prompt.context.flatten();
    let submitted = context
        .iter()
        .filter_map(text_part)
        .filter_map(|text| {
            // Compare each notice body without its timestamped envelope.
            let mut bodies = text.lines().filter(|line| line.contains("repair-"));
            let body = bodies.next();
            assert!(bodies.next().is_none(), "one repair per notice");
            body.or_else(|| text.contains("resume work").then_some(text))
        })
        .collect::<Vec<_>>();
    let expected = (0..64)
        .map(|i| restored_background_tool_call_error_message(&format!("repair-{i}").into()))
        .chain(std::iter::once("resume work".to_owned()))
        .collect::<Vec<_>>();
    assert_eq!(submitted, expected);
    assert_eq!(
        event_log_count(&h, |e| matches!(e, Event::AgentPromptCreated(_))),
        1
    );
    h.shutdown().expect("shutdown");
}

/// The user must follow the approved notice even when only its append fails.
#[test]
fn changed_session_notice_retries_before_user() {
    check_changed_session_admission(true, false);
}

/// The notice alone must never start inference, including on cold replay.
#[test]
fn changed_session_notice_waits_after_user_rejection() {
    check_changed_session_admission(false, false);
}

/// Navigation queued during interception selects the branch for the still
/// uncommitted notice and its user, even if admission needs a retry.
#[test]
fn changed_session_notice_retry_follows_navigation() {
    check_changed_session_admission(true, true);
}

fn check_changed_session_admission(reject_notice: bool, navigate: bool) {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path()).expect("harness");
    let cid = ensure_test_user_agent(&mut h);
    let id = durable_agent_id_for_conversation(&h, &cid);
    h.prompt_coordination
        .pending_notices
        .changed_session_agents
        .insert((h.session_runtime.current_session_id.clone(), id.clone()));
    if navigate {
        h.publish_pending_prompt_for_agent(
            &cid,
            PendingPrompt::passive_restore_notice("old branch marker".to_owned()),
        )
        .expect("seed old branch");
    }
    let sink = connect_test_tool(&mut h, "notice-interceptor");
    h.handle_extension_event(
        "notice-interceptor",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(
                tau_proto::EventName::AGENT_PROMPT_SUBMITTED,
            )],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("register interceptor");
    let pass = |h: &mut Harness, reject| {
        let (event, _) = super::super::intercepted_payload(&sink);
        sink.lock().expect("interceptor").clear();
        if reject {
            reject_next_semantic_admission(h);
        }
        h.handle_extension_event(
            "notice-interceptor",
            TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
                action: InterceptAction::Pass(None),
            })),
        )
        .expect("pass submission");
        event
    };
    h.submit_prompt_to_agent(
        h.session_runtime.current_session_id.clone(),
        id.as_str(),
        "continue".to_owned(),
    )
    .expect("submit user");
    if navigate {
        h.publish_for_agent(
            &cid,
            Event::AgentHeadMoved(tau_proto::AgentHeadMoved {
                agent_id: id.clone(),
                head: tau_proto::AgentHead::Root,
            }),
        );
    }
    assert!(
        matches!(pass(&mut h, reject_notice), Event::AgentPromptSubmitted(p) if p.text.contains("recreate timers"))
    );
    if reject_notice && !navigate {
        h.retry_pending_agent_publish_completion(&cid);
    }
    assert!(
        matches!(pass(&mut h, !reject_notice), Event::AgentPromptSubmitted(p) if p.text == "continue")
    );
    if !reject_notice {
        h.try_advance_queue();
        assert_eq!(
            event_log_count(&h, |e| matches!(e, Event::AgentPromptCreated(_))),
            0
        );
        h.shutdown().expect("shutdown");
        drop(h);
        h = quiet_provider_harness_with_start_reason(
            td.path(),
            tau_proto::SessionStartReason::Resume,
        )
        .expect("resume");
        h.try_advance_queue();
        assert_eq!(
            event_log_count(&h, |e| matches!(e, Event::AgentPromptCreated(_))),
            0
        );
        h.submit_prompt_to_agent(
            h.session_runtime.current_session_id.clone(),
            id.as_str(),
            "continue".to_owned(),
        )
        .expect("retry user");
    }
    let prompt = read_nth_prompt_created(&h, 0);
    let context = prompt.context.flatten();
    assert!(
        !context
            .iter()
            .filter_map(text_part)
            .any(|text| text.contains("old branch marker"))
    );
    assert_eq!(
        context
            .iter()
            .filter_map(text_part)
            .filter(|text| text.contains("loaded into a different session"))
            .count(),
        1
    );
    assert!(
        context
            .iter()
            .filter_map(text_part)
            .any(|text| text.contains("continue"))
    );
    h.shutdown().expect("shutdown");
}

/// Each new canonical activation committed before its first checkpoint is
/// replay-woken once.
#[test]
fn resume_dispatches_true_activation_without_first_checkpoint() {
    let agent_id = tau_proto::AgentId::parse("main").expect("agent id");
    let cases = [
        (
            "submitted activation",
            Event::AgentPromptSubmitted(tau_proto::AgentPromptSubmitted {
                internal_content: None,
                delayed: false,
                inference_activation: true,
                agent_id: agent_id.clone(),
                text: "submitted activation".to_owned(),
                trusted_internal_spans: Vec::new(),
                message_class: tau_proto::PromptMessageClass::User,
                internal_kind: None,
                originator: tau_proto::PromptOriginator::User,
                submission_source: tau_proto::PromptSubmissionSource::HumanUi,
                display_name: None,
                ctx_id: None,
            }),
        ),
        (
            "injected activation",
            Event::AgentUserMessageInjected(tau_proto::AgentUserMessageInjected {
                discovery_context: None,
                inference_activation: true,
                agent_id: agent_id.clone(),
                text: "injected activation".to_owned(),
                message_class: tau_proto::PromptMessageClass::Internal,
            }),
        ),
        (
            "steered activation",
            Event::AgentPromptSteered(tau_proto::AgentPromptSteered {
                internal_content: None,
                delayed: false,
                self_compaction_terminal: None,
                inference_activation: true,
                submission_source: tau_proto::PromptSubmissionSource::HarnessInternal,
                agent_id,
                text: "steered activation".to_owned(),
                trusted_internal_spans: Vec::new(),
                message_class: tau_proto::PromptMessageClass::User,
                internal_kind: None,
                ctx_id: Some("ctx-1".to_owned()),
            }),
        ),
    ];

    for (text, event) in cases {
        let td = TempDir::new().expect("tempdir");
        let state = td.path().join("state");
        seed_inference_activation_event(&state, event);

        let mut h =
            quiet_provider_harness_with_start_reason(&state, tau_proto::SessionStartReason::Resume)
                .expect("resume");
        let prompt = event_log_events(&h)
            .into_iter()
            .find_map(|event| match event {
                Event::AgentPromptCreated(prompt) => Some(prompt),
                _ => None,
            })
            .unwrap_or_else(|| {
                let cid = test_user_agent(&h);
                panic!(
                    "{text}: no successor; state={:?}, dispatch={:?}, wakes={:?}, events={:?}",
                    h.agent_runtime.agent_registry.agents[&cid].turn.turn_state,
                    h.agent_runtime.agent_registry.agents[&cid]
                        .dispatch
                        .activation_dispatch,
                    h.agent_runtime.agent_registry.agents[&cid]
                        .dispatch
                        .pending_message_wakes,
                    event_log_events(&h)
                        .iter()
                        .map(Event::name)
                        .collect::<Vec<_>>()
                )
            });
        let context = serde_json::to_string(&prompt.context).expect("context");
        assert_eq!(context.matches(text).count(), 1);
        assert_eq!(
            event_log_events(&h)
                .into_iter()
                .filter(|event| matches!(event, Event::AgentInferenceDispatchStarted(_)))
                .count(),
            1
        );
        h.shutdown().expect("shutdown");
    }
}
/// Comparable readiness-deferred activations remain distinct until one
/// selected-branch checkpoint durably covers and transfers both obligations.
#[test]
fn readiness_deferred_linear_activations_share_one_checkpoint() {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path().join("state")).expect("start");
    enable_remote_compaction_for_test_model(&mut h);
    let cid = ensure_test_user_agent(&mut h);
    let agent_id = durable_agent_id_for_conversation(&h, &cid);
    set_test_agent_context_wait(
        &mut h,
        agent_id.clone(),
        path_std_collections::HashSet::from([tau_proto::ConnectionId::parse("context-provider")
            .expect("test connection id must satisfy the identifier grammar")]),
    );

    h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("linear activation A".to_owned()))
        .expect("park A");
    let branch_a = h.agent_runtime.agent_registry.agents[&cid]
        .identity
        .head
        .expect("A");
    h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("linear activation B".to_owned()))
        .expect("park B");
    let branch_b = h.agent_runtime.agent_registry.agents[&cid]
        .identity
        .head
        .expect("B");
    assert_ne!(branch_a, branch_b);
    assert_eq!(h.runtime_io.publication.idle_dispatches.len(), 2);

    finish_test_agent_context_wait(&mut h, &agent_id);
    h.drain_publish_idle_dispatches();
    let checkpoints = event_log_events(&h)
        .into_iter()
        .filter_map(|event| match event {
            Event::AgentInferenceDispatchStarted(checkpoint) => Some(checkpoint),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(checkpoints.len(), 1);
    assert_eq!(
        before_discovery_head(&h, &checkpoints[0].agent_id, checkpoints[0].through),
        tau_proto::AgentHead::Node(branch_b)
    );
    assert!(h.runtime_io.publication.idle_dispatches.is_empty());
}

/// A crash after committing only the passive prefix must not wake the
/// recipient or accumulate notices. A sibling can consume a later resume.
#[test]
fn unanswered_restore_notice_only_suppresses_its_recipient() {
    let td = TempDir::new().expect("state");
    let mut h = quiet_provider_harness(td.path()).expect("harness");
    let main = ensure_test_user_agent(&mut h);
    let session = h.session_runtime.current_session_id.clone();
    let role = h.config.selected_role.clone();
    let side = h.create_durable_user_agent(session.clone(), &role);
    let side_id = durable_agent_id_for_conversation(&h, &side);
    h.publish_pending_prompt_for_agent(
        &main,
        PendingPrompt::passive_restore_notice(restore_notice_prompt_for_elapsed(None)),
    )
    .expect("commit only the passive prefix");
    h.shutdown().expect("shutdown");
    drop(h);

    for attempt in 0..3 {
        wait_for_session_unlock(td.path(), "s1");
        let mut h = quiet_provider_harness_with_start_reason(
            td.path(),
            tau_proto::SessionStartReason::Resume,
        )
        .expect("resume");
        h.try_advance_queue();
        assert_eq!(
            event_log_count(&h, |e| matches!(e, Event::AgentPromptCreated(_))),
            0
        );
        assert_eq!(restore_notice_event_count(&h), 1);
        if attempt < 2 {
            let main = ensure_test_user_agent(&mut h);
            assert!(
                h.take_pending_restore_prompts_for_user_prompt(&main)
                    .is_empty()
            );
            assert!(
                !h.prompt_coordination
                    .pending_notices
                    .restore_sessions
                    .contains_key(&session)
            );
        } else {
            h.submit_prompt_to_agent(session.clone(), side_id.as_str(), "continue".to_owned())
                .expect("activate sibling");
            assert_eq!(
                restore_notice_context_count(&read_nth_prompt_created(&h, 0)),
                1
            );
            assert_eq!(restore_notice_event_count(&h), 2);
        }
        h.shutdown().expect("shutdown");
    }
}

/// Progress permits a new notice on the next cold resume, not on followups.
#[test]
fn restore_notice_rearms_on_resume_after_successful_inference() {
    let td = TempDir::new().expect("tempdir");
    let sp = td.path().join("state");
    seed_prior_user_message(&sp, "before restore");

    {
        let mut h =
            quiet_provider_harness_with_start_reason(&sp, tau_proto::SessionStartReason::Resume)
                .expect("first resume");

        h.submit_user_prompt(test_session_id("s1"), "first after restore".to_owned())
            .expect("submit first resumed prompt");
        let first_prompt = read_nth_prompt_created(&h, 0);
        let first_spid = first_prompt.agent_prompt_id.clone();
        let notice = restore_notice_context_text(&first_prompt)
            .expect("restore notice")
            .to_owned();
        assert_eq!(restore_notice_context_count(&first_prompt), 1);

        h.handle_provider_response_finished(provider_text_response(
            &first_spid,
            first_prompt.agent_id.clone(),
            "first answer",
        ))
        .expect("finish first prompt");
        h.submit_user_prompt(test_session_id("s1"), "second after restore".to_owned())
            .expect("submit second prompt");
        let second_prompt = read_nth_prompt_created(&h, 1);
        assert_eq!(context_text_count(&second_prompt, notice.as_str()), 1);
        assert_eq!(restore_notice_context_count(&second_prompt), 1);
        assert_eq!(restore_notice_event_count(&h), 1);
        h.handle_provider_response_finished(provider_text_response(
            &second_prompt.agent_prompt_id,
            second_prompt.agent_id.clone(),
            "second answer",
        ))
        .expect("finish second prompt before cold resume");

        h.shutdown().expect("shutdown");
    }
    wait_for_session_unlock(&sp, "s1");

    {
        let mut h =
            quiet_provider_harness_with_start_reason(&sp, tau_proto::SessionStartReason::Resume)
                .expect("second resume");

        h.submit_user_prompt(test_session_id("s1"), "third after restore".to_owned())
            .expect("submit after second resume");
        let prompt = read_nth_prompt_created(&h, 0);
        assert_eq!(restore_notice_context_count(&prompt), 2);
        assert_eq!(restore_notice_event_count(&h), 2);

        h.shutdown().expect("shutdown");
    }
}

/// Bare joins include every restored completion once, regardless of the
/// order in which the durable terminal events arrived.
#[test]
fn resumed_no_arg_wait_joins_restored_completions() {
    let td = TempDir::new().expect("tempdir");
    let sp = td.path().join("state");
    seed_background_placeholder(&sp, "restored-a", "slow_bg");
    seed_background_placeholder(&sp, "restored-b", "slow_bg");
    for (call_id, text) in [
        ("restored-b", "first restored output"),
        ("restored-a", "second restored output"),
    ] {
        seed_background_result(&sp, call_id, "slow_bg", text);
    }

    let mut h =
        quiet_provider_harness_with_start_reason(&sp, tau_proto::SessionStartReason::Resume)
            .expect("resume");
    h.submit_user_prompt(test_session_id("s1"), "collect restored calls".to_owned())
        .expect("prompt");
    for (index, id) in ["wait-restored-first", "wait-restored-second"]
        .into_iter()
        .enumerate()
    {
        let prompt = read_nth_prompt_created(&h, index);
        h.handle_provider_response_finished(provider_tool_response(
            &prompt,
            id,
            "wait",
            CborValue::Map(Vec::new()),
        ))
        .expect("provider wait");
    }

    assert!(event_log_contains_any_source(&h, |event| matches!(
        event,
        Event::ToolResult(result)
            if result.call_id.as_str() == "wait-restored-first"
                && matches!(&result.result, CborValue::Map(root)
                    if matches!(&root[0].1, CborValue::Array(members)
                        if members.len() == 2
                            && cbor_map_text(&members[0], "cause") == Some("restored-a")
                            && cbor_map_text(&members[1], "cause") == Some("restored-b")
                            && members.iter().all(|m| cbor_map_text(m, "outcome") == Some("completed"))))
    )));
    assert!(event_log_contains_any_source(&h, |event| matches!(
        event,
        Event::ToolError(error) if error.call_id.as_str() == "wait-restored-second"
    )));
    assert_eq!(
        agent_event_count(&h, |event| matches!(
            event,
            Event::AgentToolWaitSettled(settled) if matches!(settled.outcome,
                tau_proto::ToolWaitOutcome::Rejected {
                    reason: tau_proto::WaitRejectionReason::NoBackgroundCandidate
                })
        )),
        1
    );

    h.shutdown().expect("shutdown");
}

/// Ensures daemon-style injected handlers observe restored activation dispatch
/// because they are installed before rehydration and provider readiness.
#[test]
fn resume_installs_internal_handlers_before_restored_activation_dispatch() {
    struct PromptObserver(std::sync::Arc<path_std_sync::atomic::AtomicBool>);

    impl crate::InternalToolHandler for PromptObserver {
        fn tool_specs(&self) -> Vec<ToolSpec> {
            Vec::new()
        }

        fn handles(&self, _internal_tool_name: &ToolName) -> bool {
            false
        }

        fn handle_event(
            &self,
            _host: &mut crate::InternalToolHost<'_>,
            event: &Event,
        ) -> Result<(), HarnessError> {
            if matches!(event, Event::AgentPromptCreated(_)) {
                self.0.store(true, path_std_sync_atomic::Ordering::SeqCst);
            }
            Ok(())
        }
    }

    let td = TempDir::new().expect("tempdir");
    let state = td.path().join("state");
    let agent_id = tau_proto::AgentId::parse("restored-main").expect("agent id");
    {
        let sessions_dir = tau_config::settings::sessions_dir_of(&state);
        let mut sessions =
            tau_core::SessionStore::open_fixture(&sessions_dir).expect("session store");
        sessions
            .record_session_meta("s1")
            .expect("seed canonical session manifest");
        sessions
            .append_session_event(
                "s1",
                None,
                Event::SessionAgentLoaded(tau_proto::SessionAgentLoaded {
                    main: false,
                    agent_initialization_id: tau_proto::AgentInitializationId::parse("test-init")
                        .expect("test identifier must be valid"),

                    session_id: test_session_id("s1"),
                    agent_id: agent_id.clone(),
                    ephemeral: false,
                }),
            )
            .expect("seed membership");
        let mut agents = project_agent_fixture(&state);
        agents
            .append_agent_event(
                agent_id.as_str(),
                None,
                Event::AgentStarted(tau_proto::AgentStarted {
                    creator: Some(tau_proto::AgentCreator::default()),

                    agent_id: agent_id.clone(),
                    parent_agent: None,
                    role: "engineer".to_owned(),
                    display_name: None,
                    metadata: Vec::new(),
                    ephemeral: false,
                }),
            )
            .expect("seed creation");
        agents
            .append_agent_event(
                agent_id.as_str(),
                None,
                Event::AgentPromptSubmitted(tau_proto::AgentPromptSubmitted {
                    internal_content: None,
                    delayed: false,
                    agent_id: agent_id.clone(),
                    text: "resume outstanding activation".to_owned(),
                    trusted_internal_spans: Vec::new(),
                    message_class: tau_proto::PromptMessageClass::User,
                    internal_kind: None,
                    originator: tau_proto::PromptOriginator::User,
                    inference_activation: true,
                    submission_source: tau_proto::PromptSubmissionSource::HumanUi,
                    display_name: None,
                    ctx_id: None,
                }),
            )
            .expect("seed outstanding prompt");
    }

    let observed = path_std_sync::Arc::new(path_std_sync_atomic::AtomicBool::new(false));
    let dirs = tau_config::settings::TauDirs {
        config_dir: Some(state.join("config")),
        state_dir: Some(state.join("runtime")),
    };
    let mut harness = Harness::new_with_provider_and_internal_tools(
        &state,
        dirs,
        echo_runner,
        Vec::new(),
        crate::harness::TestProviderHarnessStartup {
            session_id: "s1",
            reason: tau_proto::SessionStartReason::Resume,
            storage_mode: crate::HarnessStorageMode::Durable,
            internal_tool_handlers: vec![std::sync::Arc::new(PromptObserver(observed.clone()))],
            before_session_init: None,
        },
    )
    .expect("resume harness");
    assert!(
        observed.load(std::sync::atomic::Ordering::SeqCst),
        "restored activation dispatched before injected handler installation"
    );
    harness.shutdown().expect("shutdown");
}

#[test]
fn resume_rehydrates_default_agent_conversation_from_durable_routing() {
    // Regression: after a cold resume the UI may know the selected agent id
    // from replay and send targeted prompts. The harness must rebuild the
    // live agent_id -> default conversation map from durable session
    // events.
    let td = TempDir::new().expect("tempdir");
    let sp = td.path().join("state");
    let agent_id = {
        let mut h = echo_harness(&sp).expect("start");
        h.config.selected_model = Some("test/model".into());
        h.submit_user_prompt(test_session_id("s1"), "hello".to_owned())
            .expect("submit first prompt");
        let agent_id = h
            .agent_runtime
            .agent_registry
            .agents
            .get(&test_user_agent(&h))
            .and_then(|conversation| conversation.identity.agent_id.clone())
            .expect("first prompt minted agent id");
        h.agent_runtime.agent_registry.navigation_modes.insert(
            crate::parse_agent_id(&agent_id),
            tau_proto::AgentNavigationMode::Suspended,
        );
        h.shutdown().expect("shutdown");
        agent_id
    };

    let mut h = echo_harness_with_start_reason("s1", &sp, tau_proto::SessionStartReason::Resume)
        .expect("resume");
    assert_eq!(
        h.agent_runtime.agent_registry.agent_routes.get(&agent_id),
        Some(&test_user_agent(&h))
    );
    assert_eq!(
        h.agent_runtime
            .agent_registry
            .navigation_modes
            .get(&crate::parse_agent_id(&agent_id)),
        Some(&tau_proto::AgentNavigationMode::Active)
    );
    h.shutdown().expect("shutdown");
}

/// Resume acquires writer locks and truncates torn suffixes from all semantic
/// journal classes before reconstructing runtime state. Hold publication after
/// repair invalidates the old checkpoint, then verify live capture recovers
/// when the worker retries.
#[test]
fn cold_resume_recovers_agent_session_and_restore_suffixes() {
    use std::io::Write;

    let temp = TempDir::new().expect("tempdir");
    let state_dir = temp.path().join("state");
    seed_main_agent_loaded(&state_dir);
    let paths = [
        state_dir.join("agents/main/events.cbor"),
        tau_config::settings::sessions_dir_of(&state_dir).join("s1/events.cbor"),
        tau_config::settings::sessions_dir_of(&state_dir).join("s1/restore-events.cbor"),
    ];
    for path in &paths {
        std::fs::create_dir_all(path.parent().expect("journal parent")).expect("create parent");
        path_std_fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .expect("open journal")
            .write_all(&[1, 2, 3])
            .expect("append torn header");
    }
    let checkpoint_obstacle = state_dir.join("agents/main/meta.json.tmp");
    std::fs::create_dir(&checkpoint_obstacle).expect("hold checkpoint publication");

    let mut harness =
        quiet_provider_harness_with_start_reason(&state_dir, tau_proto::SessionStartReason::Resume)
            .expect("resume harness");

    assert!(harness.session_runtime.agent_store.agent("main").is_some());
    let main_id = tau_proto::AgentId::parse("main").expect("agent id");
    let owner = harness
        .session_runtime
        .persistence_owner
        .as_ref()
        .expect("durable harness has persistence owner");
    owner.wait_for_stream_failure_for_test(
        &tau_core::StreamIdentity::Agent(main_id.clone()),
        tau_core::PersistenceFailureKind::Sync,
    );
    let agents = state_dir.join("agents");
    assert!(matches!(
        tau_core::AgentJournalSnapshot::capture(&agents, [main_id.clone()]),
        Err(tau_core::AgentStoreError::Read { path, source })
            if path == agents.join("main/meta.json") && source.kind() == std::io::ErrorKind::NotFound
    ));
    let active_entry = tau_core::list_agent_entries(&agents)
        .expect("list active agents")
        .into_iter()
        .find(|entry| entry.id == main_id)
        .expect("active main agent entry");
    assert_eq!(active_entry.status, tau_core::AgentListStatus::Busy);
    assert_eq!(
        active_entry.identity,
        tau_core::AgentListIdentity::UnverifiedArtifact
    );
    assert!(active_entry.summary.is_none());

    std::fs::remove_dir(&checkpoint_obstacle).expect("release checkpoint publication");
    assert_eq!(
        owner.wait_for_latest_durability_for_test(std::time::Duration::from_secs(5)),
        tau_core::DurabilityBarrierOutcome::Durable
    );
    let active_snapshot = tau_core::AgentJournalSnapshot::capture(&agents, [main_id.clone()])
        .expect("running harness exposes the republished checkpoint");
    assert!(
        !active_snapshot
            .records(&main_id)
            .expect("selected active journal")
            .collect::<Result<Vec<_>, _>>()
            .expect("valid active checkpoint prefix")
            .is_empty()
    );
    // Release the writer leases before checking the repaired complete EOF.
    harness.shutdown().expect("shutdown resumed harness");
    drop(harness);
    for path in &paths {
        let bytes = std::fs::read(path).expect("recovered journal");
        assert!(!bytes.ends_with(&[1, 2, 3]));
    }
    tau_core::AgentStore::open(&agents).expect("strict agent replay");
    let sessions_dir = tau_config::settings::sessions_dir_of(&state_dir);
    let session_store = tau_core::SessionStore::open(&sessions_dir).expect("strict session replay");
    session_store
        .session_restore_events("s1")
        .expect("strict restore replay");
    let released_entry = tau_core::list_agent_entries(&agents)
        .expect("list agents")
        .into_iter()
        .find(|entry| entry.id == main_id)
        .expect("main agent entry");
    assert_eq!(released_entry.status, tau_core::AgentListStatus::Fresh);
}
/// A cold boot preserves one unresolved ordinary outer turn without duplicating
/// its start, then accounts a later completed turn alongside the crash
/// boundary.
#[test]
fn cold_reopen_preserves_unterminated_outer_turn_and_accounts_next_turn() {
    let td = TempDir::new().expect("tempdir");
    let state = td.path().join("state");
    let mut first = echo_harness(&state).expect("first harness");
    let cid = ensure_test_user_agent(&mut first);
    let agent_id = durable_agent_id_for_conversation(&first, &cid);
    let session_id = first.session_runtime.current_session_id.clone();
    first
        .dispatch_prompt_for_agent(&cid, PendingPrompt::user("crash boundary".to_owned()))
        .expect("dispatch unresolved prompt");
    let unresolved_prompt_id = first.agent_runtime.agent_registry.agents[&cid]
        .dispatch
        .in_flight_prompt
        .clone()
        .expect("unresolved prompt");
    let expected_turn_id = tau_proto::AgentOuterTurnId::for_prompt(&unresolved_prompt_id);
    assert_eq!(
        first
            .session_runtime
            .agent_store
            .snapshot_agent_events_for_test(agent_id.as_str())
            .expect("first records")
            .iter()
            .filter(|record| matches!(
                &record.event,
                Event::AgentOuterTurnStarted(started)
                    if started.outer_turn_id == expected_turn_id
                        && started.agent_prompt_id == unresolved_prompt_id
            ))
            .count(),
        1
    );
    first.shutdown().expect("first shutdown");
    drop(first);

    let mut second = echo_harness_with_start_reason(
        session_id.as_str(),
        &state,
        tau_proto::SessionStartReason::Resume,
    )
    .expect("second harness");
    let resumed_cid = second.agent_runtime.agent_registry.agent_routes[agent_id.as_str()].clone();
    let resumed_records = second
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(agent_id.as_str())
        .expect("resumed records");
    assert_eq!(
        resumed_records
            .iter()
            .filter(|record| matches!(
                &record.event,
                Event::AgentOuterTurnStarted(started)
                    if started.outer_turn_id == expected_turn_id
            ))
            .count(),
        1,
        "cold restore must not duplicate the unresolved start"
    );
    assert!(!resumed_records.iter().any(|record| matches!(
        &record.event,
        Event::AgentOuterTurnFinished(finished)
            if finished.outer_turn_id == expected_turn_id
    )));

    submit_authenticated_ui_prompt(
        &mut second,
        agent_id.clone(),
        "completed after restart",
        tau_proto::PromptMessageClass::User,
    )
    .expect("dispatch completed prompt");
    let completed_prompt_id = second.agent_runtime.agent_registry.agents[&resumed_cid]
        .dispatch
        .in_flight_prompt
        .clone()
        .expect("completed prompt");
    let completed_turn_id = expected_turn_id.clone();
    second
        .handle_provider_response_finished(provider_text_response(
            &completed_prompt_id,
            agent_id.clone(),
            "done",
        ))
        .expect("finish post-restart prompt");
    second.shutdown().expect("second shutdown");
    drop(second);

    let stats = tau_session_inspect::read_session_stats(
        &tau_config::settings::sessions_dir_of(&state),
        &session_id,
    )
    .expect("read stats")
    .expect("session stats");
    let agent = stats
        .agents
        .iter()
        .find(|stats| stats.agent_id == agent_id)
        .expect("agent stats");
    assert_eq!(agent.totals.outer_turns_started, 2);
    assert_eq!(agent.totals.outer_turns_finished, 1);
    assert_eq!(agent.totals.outer_turns_unterminated, 1);
    let records = tau_core::AgentStore::open(state.join("agents"))
        .expect("agent store")
        .snapshot_agent_events_for_test(agent_id.as_str())
        .expect("final records");
    let starts = records
        .iter()
        .filter_map(|record| match &record.event {
            Event::AgentOuterTurnStarted(started) => Some(started),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(starts.len(), 2);
    assert_eq!(starts[0].outer_turn_id, expected_turn_id);
    assert_ne!(
        starts[1].agent_prompt_id, completed_prompt_id,
        "the queued fresh user prompt starts only after the interrupted turn finishes"
    );
    assert_ne!(starts[0].runtime_id, starts[1].runtime_id);
    assert!(records.iter().any(|record| matches!(
        &record.event,
        Event::AgentOuterTurnFinished(finished)
            if finished.outer_turn_id == completed_turn_id
    )));
}

#[test]
fn cross_session_submission_is_rejected() {
    // The harness owns one session at a time. A UserMessage with
    // a different session id must not silently spin up a second
    // session — it gets rejected with a clear reason.
    let td = TempDir::new().expect("tempdir");
    let sp = td.path().join("state");
    let mut h = echo_harness(&sp).expect("start"); // bound to "s1"

    h.config.selected_model = Some("test/model".into());
    let submission = h
        .submit_user_prompt(test_session_id("chat-1"), "hello".to_owned())
        .expect("submit");
    match submission {
        PromptSubmission::Rejected { reason } => {
            assert!(reason.contains("s1"), "reason should name bound session");
            assert!(reason.contains("chat-1"), "reason should name rejected id");
        }
        other => panic!("expected Rejected, got {other:?}"),
    }
    assert!(
        h.agent_runtime
            .agent_registry
            .agents
            .values()
            .all(|agent| agent.dispatch.pending_prompts.is_empty()),
        "rejected prompt must not queue"
    );
    assert!(
        h.session_runtime.store.session("chat-1").is_none(),
        "rejected session must not be created"
    );

    h.shutdown().expect("shutdown");
}

#[test]
fn restore_notice_elapsed_format_uses_minutes_hours_and_days() {
    // The restore notice is model-visible hidden context, so keep the elapsed
    // wording compact and deterministic while still warning about outside
    // changes since the durable transcript stopped.
    assert!(
        restore_notice_prompt_for_elapsed(Some(Duration::from_secs(59)))
            .contains("Less than 1 minute has passed since the last recorded session event")
    );
    assert!(
        restore_notice_prompt_for_elapsed(Some(Duration::from_secs(60)))
            .contains("1 minute has passed since the last recorded session event")
    );
    assert!(
        restore_notice_prompt_for_elapsed(Some(Duration::from_secs(42 * 60)))
            .contains("42 minutes have passed since the last recorded session event")
    );
    assert!(
        restore_notice_prompt_for_elapsed(Some(Duration::from_secs(2 * 60 * 60)))
            .contains("2 hours have passed since the last recorded session event")
    );
    assert!(
        restore_notice_prompt_for_elapsed(Some(Duration::from_secs(3 * 24 * 60 * 60)))
            .contains("3 days have passed since the last recorded session event")
    );
    assert!(
        restore_notice_prompt_for_elapsed(None)
            .contains("recreate timers or other session-scoped setup if still needed")
    );
}

/// A fresh agent's committed creation predates membership but is local, for
/// both the canonical main and independently created side agents.
#[test]
fn fresh_main_and_side_agents_do_not_get_changed_session_notice() {
    let td = TempDir::new().expect("state");
    let mut h = quiet_provider_harness(td.path()).expect("harness");
    configure_main_role(&mut h, "engineer");
    let main = h.ensure_main_agent().expect("main start").expect("main");
    let session = h.session_runtime.current_session_id.clone();
    let role = h.config.selected_role.clone();
    let side = h.create_durable_user_agent(session, &role);
    assert_ne!(main, side);
    for cid in [main, side] {
        assert!(
            h.take_pending_restore_prompts_for_user_prompt(&cid)
                .is_empty()
        );
    }
    h.shutdown().expect("shutdown");
}

/// Even a same-session restart must admit every writer project. Moving through
/// an allowed intermediate project cannot relabel earlier records. A denied
/// startup never reaches the point at which an early subscriber can attach.
#[test]
fn saved_agent_project_scope_precedes_resume_and_subscriber_replay() {
    use std::os::unix::fs::symlink;
    let td = TempDir::new().expect("state");
    let state = td.path().join("state");
    let project_link = state.join("test-project");
    std::fs::create_dir(&state).expect("create state directory");
    let a = td.path().join("original");
    let b = td.path().join("intermediate");
    for root in [&a, &b] {
        std::fs::create_dir(root).expect("create project directory");
    }
    symlink(&a, &project_link).expect("select original project");
    let mut h = quiet_provider_harness(&state).expect("first harness");
    let cid = ensure_test_user_agent(&mut h);
    h.shutdown().expect("flush writer");
    drop(h);
    let switch = |root: &Path| {
        std::fs::remove_file(&project_link).expect("remove project alias");
        symlink(root, &project_link).expect("select new project");
    };
    let configure = |setting: &str, source: &Path| {
        std::fs::create_dir_all(state.join("config")).expect("create config directory");
        std::fs::write(
            state.join("config/harness.yaml"),
            format!(
                "{setting}:\n  allow_project_roots: [{}]\n",
                serde_json::to_string(source).expect("serialized project")
            ),
        )
        .expect("write harness settings");
    };
    let denied = || {
        let error = quiet_provider_harness_for_with_start_reason_storage_mode_and_hook(
            "s1",
            &state,
            tau_proto::SessionStartReason::Resume,
            crate::HarnessStorageMode::Durable,
            Some(Box::new(|_| {
                panic!("denied history reached subscriber startup")
            })),
        )
        .err()
        .expect("resume denied");
        assert!(
            error.to_string().contains("agent_load.allow_project_roots"),
            "{error}"
        );
    };
    switch(&b);
    configure("agent_trace_export", &a);
    denied();
    configure("agent_load", &a);
    let mut h =
        quiet_provider_harness_with_start_reason(&state, tau_proto::SessionStartReason::Resume)
            .expect("explicitly admitted original project");
    assert!(h.agent_runtime.agent_registry.agents.contains_key(&cid));
    h.shutdown().expect("flush writer");
    drop(h);
    switch(td.path());
    configure("agent_load", &b);
    denied();
}

/// A single unattributed occurrence in otherwise local history cannot be
/// grandfathered by the session ID or even the broadest explicit project grant.
#[test]
fn unstamped_saved_agent_denies_wildcard_without_modifying_history() {
    let td = TempDir::new().expect("fixture root");
    let state = td.path();
    let mut h = quiet_provider_harness(state).expect("start harness");
    let agent = ensure_test_user_agent(&mut h);
    let mut records = h
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(agent.as_str())
        .expect("read committed agent records")
        .to_vec();
    h.shutdown().expect("flush writer");
    drop(h);
    records
        .last_mut()
        .expect("agent journal has records")
        .trace_origin = None;
    interrupted_inference::install_agent_crash_cut(state, agent.as_str(), &records);
    std::fs::create_dir_all(state.join("config")).expect("create config directory");
    std::fs::write(
        state.join("config/harness.yaml"),
        "agent_load: { allow_project_roots: ['/**'] }\n",
    )
    .expect("write wildcard policy");
    let journal = state
        .join("agents")
        .join(agent.as_str())
        .join("events.cbor");
    let before = std::fs::read(&journal).expect("read original journal");
    let error =
        quiet_provider_harness_with_start_reason(state, tau_proto::SessionStartReason::Resume)
            .err()
            .expect("legacy denied");
    assert!(
        error
            .to_string()
            .contains("lacks a recorded writer project"),
        "{error}"
    );
    assert_eq!(
        before,
        std::fs::read(journal).expect("read refused journal")
    );
}

/// A local checkpoint cannot authorize an unlocked suffix. Busy retry and
/// actual project denial are distinguishable and neither admits membership.
#[test]
fn busy_saved_agent_requires_stable_project_preflight_even_with_local_checkpoint() {
    let td = TempDir::new().expect("state");
    let state = td.path();
    let mut h = quiet_provider_harness(state).expect("start");
    let agent = ensure_test_user_agent(&mut h);
    h.shutdown().expect("flush local journal");
    drop(h);
    let dir = state.join("agents").join(agent.as_str());
    let checkpoint = std::fs::read(dir.join("meta.json")).expect("local checkpoint");
    let mut store = project_agent_fixture(state);
    store.bind_trace_origin("writer-b".parse().expect("session"), Path::new("/foreign"));
    store
        .append_agent_event(
            agent.as_str(),
            None,
            Event::AgentDisplayNameSet(tau_proto::AgentDisplayNameSet {
                agent_id: agent.clone(),
                display_name: "foreign name".into(),
            }),
        )
        .expect("append foreign suffix");
    drop(store);
    std::fs::write(dir.join("meta.json"), checkpoint).expect("restore local prefix checkpoint");
    let lock = path_std_fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(dir.join("lock"))
        .expect("agent lock");
    lock.try_lock_exclusive().expect("other writer");
    let denied = || {
        quiet_provider_harness_with_start_reason(state, tau_proto::SessionStartReason::Resume)
            .err()
            .expect("startup must refuse")
            .to_string()
    };
    assert!(denied().contains("retry after its writer releases"));
    drop(lock);
    assert!(denied().contains("agent_load.allow_project_roots"));
}

/// Loading an existing transcript into a different session must warn the agent
/// once that operational extension state, especially timers, may not follow it.
#[test]
fn existing_agent_loaded_into_different_session_gets_session_state_notice() {
    for allow in [false, true] {
        let td = TempDir::new().expect("tempdir");
        let mut seeded = project_agent_fixture(td.path());
        let agent_id = tau_proto::AgentId::parse("existing-agent").expect("agent id");
        let root = td
            .path()
            .join("test-project")
            .canonicalize()
            .expect("fixture root");
        let source = if allow {
            root.as_path()
        } else {
            Path::new("/outside")
        };
        seeded.bind_trace_origin("source".parse().expect("source session id"), source);
        seeded
            .append_agent_event(
                agent_id.as_str(),
                None,
                Event::AgentStarted(tau_proto::AgentStarted {
                    creator: Some(tau_proto::AgentCreator::default()),

                    parent_agent: None,
                    agent_id: agent_id.clone(),
                    role: "engineer".to_owned(),
                    display_name: None,
                    metadata: Vec::new(),
                    ephemeral: false,
                }),
            )
            .expect("seed existing agent");

        drop(seeded);
        let mut h = quiet_provider_harness(td.path()).expect("harness");
        let cid = crate::parse_agent_id(agent_id.as_str());
        let mut agent = Agent::new(
            cid.clone(),
            1,
            h.session_runtime.current_session_id.clone(),
            tau_proto::PromptOriginator::User,
            None,
            None,
        );
        agent.identity.role = Some("engineer".to_owned());
        agent.identity.agent_id = Some(agent_id.clone());
        h.agent_runtime
            .agent_registry
            .agents
            .insert(cid.clone(), agent);
        let sink = connect_test_tool(&mut h, "load-observer");
        let selectors = vec![
            EventSelector::Prefix("agent.".into()),
            EventSelector::Exact(tau_proto::EventName::SESSION_AGENT_LOADED),
        ];
        h.complete_subscription(
            &crate::test_connection_id("load-observer"),
            selectors.clone(),
            selectors,
        )
        .expect("subscribe observer");
        sink.lock().expect("subscriber").clear();
        h.ensure_loaded_agent_for_agent(&cid, &agent_id);
        if !allow {
            assert!(
                !h.agent_runtime
                    .agent_registry
                    .agent_routes
                    .contains_key(&agent_id)
            );
            assert!(
                !h.session_runtime
                    .store
                    .load_session("s1")
                    .expect("read roster")
                    .expect("bound session")
                    .loaded_agents()
                    .contains(&&agent_id)
            );
            assert!(sink.lock().expect("subscriber").iter().all(|r| !matches!(&r.frame, HarnessOutputMessage::Deliver(d) if d.replay || matches!(d.event.as_ref(), Event::SessionAgentLoaded(_)))));
            assert!(
                h.session_runtime
                    .agent_store
                    .agent_events(agent_id.as_str())
                    .is_err(),
                "subscriber fallback must also deny"
            );
            h.shutdown().expect("flush writer");
            continue;
        }

        assert!(
            !event_log_contains_any_source(&h, |event| matches!(
                event,
                Event::AgentPromptCreated(_)
            )),
            "loading must not create a standalone notice turn"
        );
        h.submit_prompt_to_agent(
            h.session_runtime.current_session_id.clone(),
            agent_id.as_str(),
            "continue in this session".to_owned(),
        )
        .expect("submit user prompt");
        let prompt = read_nth_prompt_created(&h, 0);
        let context = prompt.context.flatten();
        let notice = context
            .iter()
            .filter_map(text_part)
            .find(|text| text.contains("loaded into a different session"))
            .expect("changed-session notice in user turn");
        assert!(notice.contains("recreate timers"));
        assert!(
            h.take_pending_restore_prompts_for_user_prompt(&cid)
                .is_empty(),
            "changed-session notice must be one-shot"
        );

        h.shutdown().expect("shutdown");
    }
}

/// A cleanup-held durable agent lock prevents the existing-agent load path from
/// mutating or publishing session membership.
#[test]
fn locked_existing_agent_cannot_publish_durable_session_membership() {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path()).expect("harness");
    let agent_id = tau_proto::AgentId::parse("cleanup-locked-agent").expect("agent id");
    h.append_direct_agent_semantic_event(
        agent_id.as_str(),
        tau_core::AgentEventParent::InheritHead,
        Event::AgentStarted(tau_proto::AgentStarted {
            creator: Some(tau_proto::AgentCreator::default()),
            parent_agent: None,
            agent_id: agent_id.clone(),
            role: "engineer".to_owned(),
            display_name: None,
            metadata: Vec::new(),
            ephemeral: false,
        }),
    )
    .expect("seed durable agent");
    h.session_runtime
        .agent_store
        .release_managed_agents(Duration::from_secs(1))
        .expect("release seeded writer");
    let cleanup_lock = path_std_fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(td.path().join("agents/cleanup-locked-agent/lock"))
        .expect("cleanup lock");
    cleanup_lock
        .try_lock_exclusive()
        .expect("hold cleanup lock");
    let cid = crate::parse_agent_id(agent_id.as_str());
    let mut agent = Agent::new(
        cid.clone(),
        1,
        h.session_runtime.current_session_id.clone(),
        tau_proto::PromptOriginator::User,
        None,
        None,
    );
    agent.identity.role = Some("engineer".to_owned());
    agent.identity.agent_id = Some(agent_id.clone());
    h.agent_runtime
        .agent_registry
        .agents
        .insert(cid.clone(), agent);

    h.ensure_loaded_agent_for_agent(&cid, &agent_id);

    assert!(
        !h.agent_runtime
            .agent_registry
            .session_loaded
            .contains(&agent_id)
    );
    assert!(event_log_events(&h).iter().all(|event| !matches!(
        event,
        Event::SessionAgentLoaded(loaded) if loaded.agent_id == agent_id
    )));
    h.shutdown().expect("shutdown");
}

/// Reloading an agent within the same durable session must not mislabel that
/// ordinary lifecycle transition as a move to another session.
#[test]
fn same_session_agent_reload_does_not_repeat_changed_session_notice() {
    let td = TempDir::new().expect("tempdir");
    let agent_id = seed_agent_in_other_session(td.path());
    let mut h = quiet_provider_harness(td.path()).expect("harness");
    check_same_session_agent_reload(&mut h, &agent_id);
    h.shutdown().expect("shutdown");
}

/// Ephemeral session journals intentionally have no durable events, so runtime
/// membership history must still prevent false changed-session warnings.
#[test]
fn ephemeral_same_session_agent_reload_does_not_warn() {
    let td = TempDir::new().expect("tempdir");
    let agent_id = seed_agent_in_other_session(td.path());
    let mut h = quiet_provider_harness_ephemeral(td.path()).expect("harness");
    check_same_session_agent_reload(&mut h, &agent_id);
    h.shutdown().expect("shutdown");
}

/// Create a real saved identity that is new to the receiving fixture session.
fn seed_agent_in_other_session(state: &Path) -> tau_proto::AgentId {
    let mut source = echo_harness_for("source-session", state).expect("source harness");
    let cid = ensure_test_user_agent(&mut source);
    let agent_id = durable_agent_id_for_conversation(&source, &cid);
    source.shutdown().expect("shutdown source session");
    agent_id
}

/// Consume the first cross-session warning and reload the same saved ID.
fn check_same_session_agent_reload(h: &mut Harness, agent_id: &tau_proto::AgentId) {
    let session_id = h.session_runtime.current_session_id.clone();
    let contains_agent = |h: &mut Harness| {
        h.session_runtime
            .store
            .load_session(session_id.as_str())
            .expect("read membership")
            .expect("current session")
            .contains_agent(agent_id)
    };
    let load = |h: &mut Harness, runtime_id| {
        let cid = crate::parse_agent_id(runtime_id);
        let mut agent = Agent::new(
            cid.clone(),
            h.mint_agent_runtime_incarnation(),
            session_id.clone(),
            tau_proto::PromptOriginator::User,
            None,
            None,
        );
        agent.identity.role = Some(h.config.selected_role.clone());
        agent.identity.agent_id = Some(agent_id.clone());
        h.agent_runtime
            .agent_registry
            .agents
            .insert(cid.clone(), agent);
        h.ensure_loaded_agent_for_agent(&cid, agent_id);
        drive_harness_until_history_complete(h);
        assert!(contains_agent(h));
        let registry = &h.agent_runtime.agent_registry;
        assert!(registry.session_loaded.contains(agent_id));
        assert_eq!(registry.agent_routes.get(agent_id), Some(&cid));
        let agent = registry.agents.get(&cid).expect("live loaded runtime");
        assert_eq!(agent.identity.agent_id.as_ref(), Some(agent_id));
        assert_eq!(agent.identity.session_id, session_id);
        cid
    };

    let old_cid = load(h, "same-session-first-runtime");
    let notices = h.take_pending_restore_prompts_for_user_prompt(&old_cid);
    let [notice] = notices.as_slice() else {
        panic!("first load must deliver exactly one changed-session notice");
    };
    assert!(notice.text.contains("loaded into a different session"));

    assert!(h.unload_agent_from_session_if_loaded(&session_id, agent_id.as_str()));
    assert!(!contains_agent(h));
    let registry = &h.agent_runtime.agent_registry;
    assert!(!registry.agents.contains_key(&old_cid));
    assert!(!registry.agent_routes.contains_key(agent_id));

    let cid = load(h, "same-session-reload-runtime");
    assert!(
        h.take_pending_restore_prompts_for_user_prompt(&cid)
            .is_empty()
    );
}

/// A completed durable worker must not recover the transient start request as
/// the owner of future turns. This regression also preserves semantic turn
/// closure when a resumed replacement reaches Idle while its published
/// presentation state is already Idle, so queued targeted input advances once.
#[test]
fn cold_restored_completed_worker_is_ordinary_and_remains_loaded() {
    let td = TempDir::new().expect("tempdir");
    let sp = td.path().join("state");
    let worker_agent_id = {
        let mut h = echo_harness(&sp).expect("start");
        let worker_agent_id = completed_delegate(&mut h);
        h.shutdown().expect("shutdown first boot");
        worker_agent_id
    };

    let mut h = echo_harness_with_start_reason("s1", &sp, tau_proto::SessionStartReason::Resume)
        .expect("resume");
    h.config.selected_model = Some("test/model".into());
    let worker_cid = h
        .agent_runtime
        .agent_registry
        .agent_routes
        .get(worker_agent_id.as_str())
        .cloned()
        .expect("restored worker route");
    let worker = h
        .agent_runtime
        .agent_registry
        .agents
        .get(&worker_cid)
        .expect("restored worker");
    assert!(worker.identity.originator.is_user());
    assert!(matches!(worker.turn.turn_state, AgentTurnState::Idle));
    assert_eq!(
        h.agent_runtime
            .agent_registry
            .navigation_modes
            .get(&worker_agent_id),
        Some(&tau_proto::AgentNavigationMode::ActiveAuto)
    );

    h.handle_authenticated_ui_prompt_submitted(
        crate::harness::harness_connection_id(),
        UiPromptSubmitted {
            response_schema: None,
            delivery_delay: None,
            literal: false,
            session_id: test_session_id("s1"),
            text: "fresh worker turn".to_owned(),
            agent_id: worker_agent_id.clone(),
            message_class: tau_proto::PromptMessageClass::User,
            originator: tau_proto::PromptOriginator::User,
            ctx_id: None,
        },
    )
    .expect("submit fresh worker turn");
    assert!(
        h.runtime_io.delegates.next().is_none(),
        "human adoption retires automatic unload authority"
    );
    assert_eq!(
        h.agent_runtime
            .agent_registry
            .navigation_modes
            .get(&worker_agent_id),
        Some(&tau_proto::AgentNavigationMode::Active),
        "accepted direct UI input overrides the restored delegated default"
    );
    let fresh_prompt_id = h
        .prompt_coordination
        .prompt_runtime
        .agents
        .iter()
        .find_map(|(prompt_id, cid)| (cid == &worker_cid).then_some(prompt_id.clone()))
        .expect("fresh worker prompt");
    assert!(
        read_prompt_created(&h, &fresh_prompt_id)
            .originator
            .is_user()
    );
    let fresh_outer_turn_id = tau_proto::AgentOuterTurnId::for_prompt(&fresh_prompt_id);
    h.agent_runtime
        .agent_registry
        .agents
        .get_mut(&worker_cid)
        .expect("restored worker")
        .turn
        .published_runtime_state = tau_proto::AgentRuntimeState::Idle;
    h.handle_authenticated_ui_prompt_submitted(
        crate::harness::harness_connection_id(),
        UiPromptSubmitted {
            response_schema: None,
            delivery_delay: None,
            literal: false,
            session_id: test_session_id("s1"),
            text: "queued behind resumed replacement".to_owned(),
            agent_id: worker_agent_id.clone(),
            message_class: tau_proto::PromptMessageClass::User,
            originator: tau_proto::PromptOriginator::User,
            ctx_id: None,
        },
    )
    .expect("queue second targeted worker turn");
    assert_eq!(
        h.agent_runtime.agent_registry.agents[&worker_cid]
            .dispatch
            .in_flight_prompt
            .as_ref(),
        Some(&fresh_prompt_id),
        "the second targeted activation stays behind the active replacement"
    );
    let turn_generation_before_finish = h.agent_runtime.agent_registry.agents[&worker_cid]
        .turn
        .turn_generation;
    let events_before_finish = event_log_events(&h).len();
    h.handle_provider_response_finished(provider_text_response(
        &fresh_prompt_id,
        worker_agent_id.clone(),
        "fresh worker response",
    ))
    .expect("finish fresh worker turn");
    let queued_prompt_id = h.agent_runtime.agent_registry.agents[&worker_cid]
        .dispatch
        .in_flight_prompt
        .clone()
        .expect("queued targeted activation advances after the committed finish");
    assert_ne!(queued_prompt_id, fresh_prompt_id);
    let queued_outer_turn_id = tau_proto::AgentOuterTurnId::for_prompt(&queued_prompt_id);
    assert_eq!(
        h.agent_runtime.agent_registry.agents[&worker_cid]
            .turn
            .turn_generation,
        turn_generation_before_finish.saturating_next(),
        "only the queued replacement's real Running presentation transition advances generation"
    );
    let events_after_finish = event_log_events(&h);
    let presentation_suffix = events_after_finish[events_before_finish..]
        .iter()
        .filter_map(|event| match event {
            Event::AgentState(changed) if changed.agent_id == worker_agent_id => {
                Some(changed.state)
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        presentation_suffix,
        vec![tau_proto::AgentRuntimeState::Running],
        "semantic-only Idle closure emits no presentation change; only the promoted turn runs"
    );
    let records = h
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(worker_agent_id.as_str())
        .expect("worker journal after queued activation advances");
    assert_eq!(
        records
            .iter()
            .filter(|record| matches!(
                &record.event,
                Event::AgentOuterTurnFinished(finished)
                    if finished.outer_turn_id == fresh_outer_turn_id
            ))
            .count(),
        1,
        "the presentation-state mismatch must not suppress or duplicate semantic closure"
    );
    assert!(matches!(
        h.agent_runtime.agent_registry.agents[&worker_cid]
            .turn
            .outer_turn,
        crate::agent::OuterTurnRuntimeState::Active(ref outer_turn_id)
            if outer_turn_id == &queued_outer_turn_id
    ));
    assert!(
        !h.prompt_coordination
            .prompt_runtime
            .pending_publish_completions
            .contains_key(&worker_cid),
        "accepted finish leaves no retained publication completion"
    );
    let interaction_index = records
        .iter()
        .rposition(|record| {
            matches!(
                &record.event,
                Event::AgentUserInteractionRecorded(interaction)
                    if interaction.agent_id == worker_agent_id
            )
        })
        .expect("durable second user interaction");
    let activation_index = records
        .iter()
        .enumerate()
        .skip(interaction_index + 1)
        .find_map(|(index, record)| {
            matches!(
                &record.event,
                Event::AgentActivationQueued(queued)
                    if queued.kind == tau_proto::ActivationKind::VisibleUser
            )
            .then_some(index)
        })
        .expect("durable second activation");
    let submitted_index = records
        .iter()
        .position(|record| {
            matches!(
                &record.event,
                Event::AgentPromptSubmitted(submitted)
                    if submitted.text == "queued behind resumed replacement"
                        && submitted.submission_source
                            == tau_proto::PromptSubmissionSource::HumanUi
            )
        })
        .expect("second human UI activation submitted");
    assert_eq!(
        records
            .iter()
            .filter(|record| matches!(
                &record.event,
                Event::AgentPromptSubmitted(submitted)
                    if submitted.agent_id == worker_agent_id
                        && submitted.text == "queued behind resumed replacement"
                        && submitted.submission_source
                            == tau_proto::PromptSubmissionSource::HumanUi
            ))
            .count(),
        1,
        "the queued human activation must promote through exactly one submitted fact"
    );
    assert_eq!(
        records
            .iter()
            .filter(|record| matches!(
                &record.event,
                Event::AgentPromptSteered(steered)
                    if steered.agent_id == worker_agent_id
                        && steered.text == "queued behind resumed replacement"
                        && steered.submission_source
                            == tau_proto::PromptSubmissionSource::HumanUi
            ))
            .count(),
        0,
        "a promoted activation starts a new outer turn rather than steering the old one"
    );
    let dispatch_index = records
        .iter()
        .position(|record| {
            matches!(
                &record.event,
                Event::AgentInferenceDispatchStarted(started)
                    if started.agent_prompt_id == queued_prompt_id
            )
        })
        .expect("second inference dispatch");
    assert_eq!(
        records
            .iter()
            .filter(|record| matches!(
                &record.event,
                Event::AgentInferenceDispatchStarted(started)
                    if started.agent_prompt_id == queued_prompt_id
            ))
            .count(),
        1,
        "the promoted activation dispatches exactly once"
    );
    let started_index = records
        .iter()
        .position(|record| {
            matches!(
                &record.event,
                Event::AgentPromptStarted(started)
                    if started.agent_prompt_id == queued_prompt_id
            )
        })
        .expect("second provider prompt started");
    assert_eq!(
        records
            .iter()
            .filter(|record| matches!(
                &record.event,
                Event::AgentPromptStarted(started)
                    if started.agent_prompt_id == queued_prompt_id
            ))
            .count(),
        1,
        "the provider prompt starts exactly once"
    );
    assert!(
        interaction_index < activation_index
            && activation_index < submitted_index
            && submitted_index < dispatch_index
            && dispatch_index < started_index
    );
    h.handle_provider_response_finished(provider_text_response(
        &queued_prompt_id,
        worker_agent_id.clone(),
        "queued worker response",
    ))
    .expect("finish queued worker turn");
    let records = h
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(worker_agent_id.as_str())
        .expect("worker journal after second terminal");
    assert_eq!(
        records
            .iter()
            .filter(|record| matches!(
                &record.event,
                Event::ProviderResponseFinished(finished)
                    if finished.agent_prompt_id == queued_prompt_id
            ))
            .count(),
        1
    );
    assert_eq!(
        records
            .iter()
            .filter(|record| matches!(
                &record.event,
                Event::AgentOuterTurnFinished(finished)
                    if finished.outer_turn_id == queued_outer_turn_id
            ))
            .count(),
        1
    );
    assert!(matches!(
        h.agent_runtime.agent_registry.agents[&worker_cid]
            .turn
            .outer_turn,
        crate::agent::OuterTurnRuntimeState::None
    ));
    assert_eq!(
        h.agent_runtime
            .agent_registry
            .navigation_modes
            .get(&worker_agent_id),
        Some(&tau_proto::AgentNavigationMode::Active),
        "the implicit write survives the turn becoming idle"
    );

    assert_eq!(
        h.agent_runtime
            .agent_registry
            .agent_routes
            .get(worker_agent_id.as_str()),
        Some(&worker_cid)
    );
    assert!(
        h.agent_runtime
            .agent_registry
            .session_loaded
            .contains(&worker_agent_id)
    );
    assert!(matches!(
        h.agent_runtime
            .agent_registry
            .agents
            .get(&worker_cid)
            .expect("worker remains loaded")
            .turn
            .turn_state,
        AgentTurnState::Idle
    ));
    assert!(!event_log_contains_any_source(&h, |event| matches!(
        event,
        Event::StartAgentResult(result) if result.query_id == "q-cold-completed"
    )));
    assert!(!event_log_contains_any_source(&h, |event| matches!(
        event,
        Event::SessionAgentUnloaded(unloaded) if unloaded.agent_id == worker_agent_id
    )));
    let session_events = h
        .session_runtime
        .store
        .session_events("s1")
        .expect("session events");
    assert_eq!(
        session_events
            .iter()
            .filter(|record| matches!(
                &record.event,
                Event::SessionAgentLoaded(loaded) if loaded.agent_id == worker_agent_id
            ))
            .count(),
        1
    );
    assert_eq!(
        session_events
            .iter()
            .filter(|record| matches!(
                &record.event,
                Event::SessionAgentUnloaded(unloaded) if unloaded.agent_id == worker_agent_id
            ))
            .count(),
        0
    );
    assert!(
        h.session_runtime
            .store
            .session("s1")
            .expect("folded session")
            .contains_agent(&worker_agent_id)
    );
    h.shutdown().expect("shutdown resumed boot");
    drop(h);

    let mut restored_again =
        echo_harness_with_start_reason("s1", &sp, tau_proto::SessionStartReason::Resume)
            .expect("second cold resume");
    assert_eq!(
        restored_again
            .agent_runtime
            .agent_registry
            .navigation_modes
            .get(&worker_agent_id),
        Some(&tau_proto::AgentNavigationMode::ActiveAuto),
        "cold replay must recompute the delegated default instead of replaying Active"
    );
    restored_again
        .shutdown()
        .expect("shutdown second cold resume");
}

/// A process can stop after the terminal provider event is durable but before
/// the warm completion path returns the result and detaches the request owner.
/// Explicit-parent typed starts have no tool-call id, so cold classification
/// must still converge on the retained ordinary-worker state.
#[test]
fn cold_restore_detaches_explicit_parent_worker_at_terminal_before_teardown_cut() {
    let td = TempDir::new().expect("tempdir");
    let sp = td.path().join("state");
    let worker_agent_id = {
        let mut h = echo_harness(&sp).expect("start");
        h.config.selected_model = Some("test/model".into());
        let parent_cid = ensure_test_user_agent(&mut h);
        let parent_agent_id = durable_agent_id_for_conversation(&h, &parent_cid);
        let mut query = ext_query("q-explicit-parent-cut");
        query.parent_agent = Some(parent_agent_id);
        h.handle_start_agent_request(&crate::test_connection_id(HARNESS_CONNECTION_ID), query)
            .expect("start explicit-parent worker");
        let worker_cid = ext_query_cid(&h, "q-explicit-parent-cut").expect("worker conversation");
        let worker_agent_id = durable_agent_id_for_conversation(&h, &worker_cid);
        let worker_prompt_id = h.agent_runtime.agent_registry.agents[&worker_cid]
            .dispatch
            .in_flight_prompt
            .clone()
            .expect("worker prompt");
        let mut terminal = provider_text_response(
            &worker_prompt_id,
            worker_agent_id.clone(),
            "worker complete",
        );
        terminal.originator = tau_proto::PromptOriginator::Extension {
            name: crate::test_extension_name(HARNESS_CONNECTION_ID),
            query_id: "q-explicit-parent-cut".to_owned(),
        };

        // Deliberately persist only the terminal provider fact. This models the
        // crash cut before side-conversation classification and reduction can
        // deliver StartAgentResult and detach the completed request owner.
        h.publish_finished_response_for_agent(&worker_cid, None, &terminal, None, false);
        assert!(matches!(
            h.agent_runtime.agent_registry.agents[&worker_cid]
                .identity
                .originator,
            tau_proto::PromptOriginator::Extension { .. }
        ));
        assert!(
            h.agent_runtime.agent_registry.agents[&worker_cid]
                .identity
                .parent_agent_id
                .is_some()
        );
        assert!(
            h.agent_runtime
                .agent_registry
                .session_loaded
                .contains(&worker_agent_id)
        );
        h.shutdown().expect("shutdown at terminal cut");
        worker_agent_id
    };

    let mut h = echo_harness_with_start_reason("s1", &sp, tau_proto::SessionStartReason::Resume)
        .expect("resume terminal cut");
    h.config.selected_model = Some("test/model".into());
    let worker_cid = h
        .agent_runtime
        .agent_registry
        .agent_routes
        .get(worker_agent_id.as_str())
        .cloned()
        .expect("restored worker route");
    let worker = h
        .agent_runtime
        .agent_registry
        .agents
        .get(&worker_cid)
        .expect("restored worker");
    assert!(worker.identity.originator.is_user());
    assert!(worker.identity.source_connection.is_none());
    assert!(worker.identity.parent_agent_id.is_none());
    assert!(worker.identity.parent_tool_call_id.is_none());
    assert!(matches!(worker.turn.turn_state, AgentTurnState::Idle));
    assert_eq!(
        h.agent_runtime
            .agent_registry
            .navigation_modes
            .get(&worker_agent_id),
        Some(&tau_proto::AgentNavigationMode::ActiveAuto)
    );

    h.handle_authenticated_ui_prompt_submitted(
        crate::harness::harness_connection_id(),
        UiPromptSubmitted {
            response_schema: None,
            delivery_delay: None,
            literal: false,
            session_id: test_session_id("s1"),
            text: "fresh after terminal cut".to_owned(),
            agent_id: worker_agent_id.clone(),
            message_class: tau_proto::PromptMessageClass::User,
            originator: tau_proto::PromptOriginator::User,
            ctx_id: None,
        },
    )
    .expect("submit fresh worker turn");
    let fresh_prompt_id = h.agent_runtime.agent_registry.agents[&worker_cid]
        .dispatch
        .in_flight_prompt
        .clone()
        .expect("fresh worker prompt");
    h.handle_provider_response_finished(provider_text_response(
        &fresh_prompt_id,
        worker_agent_id.clone(),
        "fresh response",
    ))
    .expect("complete fresh worker turn");

    assert!(
        h.agent_runtime
            .agent_registry
            .agents
            .contains_key(&worker_cid)
    );
    assert!(
        h.agent_runtime
            .agent_registry
            .session_loaded
            .contains(&worker_agent_id)
    );
    assert!(!event_log_contains_any_source(&h, |event| matches!(
        event,
        Event::StartAgentResult(result) if result.query_id == "q-explicit-parent-cut"
    )));
    assert!(!event_log_contains_any_source(&h, |event| matches!(
        event,
        Event::SessionAgentUnloaded(unloaded) if unloaded.agent_id == worker_agent_id
    )));
    h.shutdown().expect("shutdown resumed worker");
}

/// Reactive context recovery is an explicit continuation, not evidence that a
/// parented start request completed. A cold resume must retain the prior
/// extension classification through the existing interrupted-recovery path.
#[test]
fn cold_restore_does_not_classify_reactive_recovery_as_completed_worker() {
    let td = TempDir::new().expect("tempdir");
    let sp = td.path().join("state");
    let worker_agent_id = {
        let mut h = quiet_provider_harness(&sp).expect("start");
        h.provider_runtime
            .model_info
            .get_mut(&"test/model".into())
            .expect("test model")
            .supports_standalone_compaction = true;
        let parent_cid = ensure_test_user_agent(&mut h);
        h.tool_routing
            .tool_runtime
            .tool_agents
            .insert("reactive-cut-call".into(), parent_cid);
        let mut query = ext_query("q-reactive-cut");
        query.tool_call_id = Some("reactive-cut-call".into());
        h.handle_start_agent_request(&crate::test_connection_id(HARNESS_CONNECTION_ID), query)
            .expect("start worker");
        let worker_cid = ext_query_cid(&h, "q-reactive-cut").expect("worker");
        let worker_agent_id = durable_agent_id_for_conversation(&h, &worker_cid);
        let inference = read_nth_prompt_created(&h, 0);
        h.handle_provider_response_finished(context_overflow_response(&inference))
            .expect("start reactive recovery");
        assert_eq!(
            read_nth_prompt_created(&h, 1).operation,
            tau_proto::PromptOperation::StandaloneCompaction
        );
        assert!(matches!(
            h.agent_runtime.agent_registry.agents[&worker_cid]
                .identity
                .originator,
            tau_proto::PromptOriginator::Extension { .. }
        ));
        h.shutdown().expect("shutdown reactive cut");
        worker_agent_id
    };

    let mut cold_reader =
        echo_harness_for("classification-only", &sp).expect("open cold journal reader");
    let originator = cold_reader
        .restored_agent_runtime_from_log(worker_agent_id.as_str())
        .originator;
    assert!(matches!(
        originator,
        tau_proto::PromptOriginator::Extension { .. }
    ));
    cold_reader.shutdown().expect("shutdown cold reader");
}

/// Cold reconstruction must use the latest committed prompt authority rather
/// than permanently inheriting the extension query that created an endpoint.
#[test]
fn cold_restore_uses_latest_committed_prompt_originator() {
    let td = TempDir::new().expect("tempdir");
    let sp = td.path().join("state");
    let worker_agent_id = {
        let mut h = quiet_provider_harness(&sp).expect("start");
        h.handle_start_agent_request(
            &crate::test_connection_id(HARNESS_CONNECTION_ID),
            ext_query("q-adopted-before-restart"),
        )
        .expect("start extension endpoint");
        let worker_cid = ext_query_cid(&h, "q-adopted-before-restart").expect("extension endpoint");
        let worker_agent_id = durable_agent_id_for_conversation(&h, &worker_cid);

        h.publish_pending_prompt_for_agent(
            &worker_cid,
            PendingPrompt::human_ui("adopt endpoint".to_owned()),
        )
        .expect("commit authenticated user authority");
        assert!(event_log_contains_any_source(&h, |event| matches!(
            event,
            Event::AgentPromptSubmitted(prompt)
                if prompt.agent_id == worker_agent_id
                    && prompt.originator == tau_proto::PromptOriginator::User
                    && prompt.submission_source
                        == tau_proto::PromptSubmissionSource::HumanUi
        )));
        h.shutdown().expect("shutdown adopted endpoint");
        worker_agent_id
    };

    let mut cold_reader =
        echo_harness_for("classification-only", &sp).expect("open cold journal reader");
    assert_eq!(
        cold_reader
            .restored_agent_runtime_from_log(worker_agent_id.as_str())
            .originator,
        tau_proto::PromptOriginator::User
    );
    cold_reader.shutdown().expect("shutdown cold reader");
}

/// Model-visible text cannot spoof harness-owned passive provenance: a normal
/// activating prompt remains active even when its bytes resemble a restore
/// notice.
#[test]
fn restore_looking_user_text_remains_an_activation() {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path()).expect("harness");
    let cid = ensure_test_user_agent(&mut h);
    let text = crate::harness::restore_notice_prompt_for_elapsed(None);

    h.dispatch_prompt_for_agent(&cid, PendingPrompt::human_ui(text.clone()))
        .expect("dispatch spoof-shaped user text");

    assert!(event_log_events(&h).into_iter().any(|event| matches!(
        event,
        Event::AgentPromptSubmitted(submitted)
            if submitted.text == text && submitted.inference_activation
    )));
    h.shutdown().expect("shutdown");
}

/// A completed checkpoint consumes every true activation through its head,
/// leaves a later true node pending once, and an uncompleted replacement
/// checkpoint restores through an interrupted failure and fresh dispatch. This
/// guards `SPEC-compaction-and-context-recovery`.
#[test]
fn replay_respects_activation_checkpoint_ranges_and_uncertainty() {
    let td = TempDir::new().expect("tempdir");
    let state = td.path().join("state");
    seed_main_agent_loaded(&state);
    let agent_id = tau_proto::AgentId::parse("main").expect("agent id");
    let mut store = project_agent_fixture(&state);
    for text in ["activation A", "activation B"] {
        append_seed_agent_event(
            &mut store,
            Event::AgentPromptSubmitted(tau_proto::AgentPromptSubmitted {
                internal_content: None,
                delayed: false,
                inference_activation: true,
                agent_id: agent_id.clone(),
                text: text.to_owned(),
                trusted_internal_spans: Vec::new(),
                message_class: tau_proto::PromptMessageClass::User,
                internal_kind: None,
                originator: tau_proto::PromptOriginator::User,
                submission_source: tau_proto::PromptSubmissionSource::HumanUi,
                display_name: None,
                ctx_id: None,
            }),
        );
    }
    let through = store
        .agent("main")
        .and_then(tau_core::AgentTree::head)
        .expect("second activation head");
    let completed_prompt_id = test_agent_prompt_id("ap-main-completed");
    append_seed_agent_event(
        &mut store,
        Event::AgentInferenceDispatchStarted(tau_proto::AgentInferenceDispatchStarted {
            output_length_continuation: None,
            agent_id: agent_id.clone(),
            transaction_id: None,
            agent_prompt_id: completed_prompt_id.clone(),
            through: tau_proto::AgentHead::Node(through),
            model: tau_proto::ModelId::from("provider/model"),
            operation: tau_proto::PromptOperation::Inference,
            activation_cut: tau_proto::AgentHead::Root,
        }),
    );
    append_seed_agent_event(
        &mut store,
        Event::ProviderResponseFinished(provider_text_response(
            &completed_prompt_id,
            agent_id.clone(),
            "completed response",
        )),
    );
    append_seed_agent_event(
        &mut store,
        Event::AgentPromptSubmitted(tau_proto::AgentPromptSubmitted {
            internal_content: None,
            delayed: false,
            inference_activation: true,
            agent_id,
            text: "activation C".to_owned(),
            trusted_internal_spans: Vec::new(),
            message_class: tau_proto::PromptMessageClass::User,
            internal_kind: None,
            originator: tau_proto::PromptOriginator::User,
            submission_source: tau_proto::PromptSubmissionSource::HumanUi,
            display_name: None,
            ctx_id: None,
        }),
    );
    drop(store);

    let uncertain_prompt_id = {
        let mut h =
            quiet_provider_harness_with_start_reason(&state, tau_proto::SessionStartReason::Resume)
                .expect("first resume");
        let prompt = read_nth_prompt_created(&h, 0);
        let uncertain_prompt_id = prompt.agent_prompt_id.clone();
        let context = serde_json::to_string(&prompt.context).expect("context");
        assert_eq!(context.matches("activation C").count(), 1);
        assert_eq!(
            event_log_events(&h)
                .into_iter()
                .filter(|event| matches!(event, Event::AgentInferenceDispatchStarted(_)))
                .count(),
            1,
            "later activation should be checkpointed exactly once"
        );
        h.shutdown().expect("shutdown");
        uncertain_prompt_id
    };

    let mut h =
        quiet_provider_harness_with_start_reason(&state, tau_proto::SessionStartReason::Resume)
            .expect("uncertain resume");
    let records = h
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test("main")
        .expect("restored records");
    assert_eq!(
        records
            .iter()
            .filter(|record| matches!(
                &record.event,
                Event::ProviderResponseFinished(response)
                    if response.agent_prompt_id == uncertain_prompt_id
                        && response.interrupted_retry
            ))
            .count(),
        1,
        "cold recovery closes the exact old owner once without HumanUI input"
    );
    let successor = read_nth_prompt_created(&h, 0);
    assert_ne!(successor.agent_prompt_id, uncertain_prompt_id);
    let context = serde_json::to_string(&successor.context).expect("context");
    assert_eq!(context.matches("activation C").count(), 1);
    h.shutdown().expect("shutdown");
}

/// Dispatching work to a loaded durable agent refreshes its session retention
/// hint while preserving the manifest's canonical creation timestamp.
#[test]
fn durable_agent_dispatch_extends_session_retention() {
    let td = TempDir::new().expect("tempdir");
    let mut h = echo_harness(td.path().join("state")).expect("harness");
    let cid = ensure_test_user_agent(&mut h);
    let (meta_path, created_at) = stale_prepared_session_manifest(&h);

    h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("operational use".to_owned()))
        .expect("dispatch prompt");

    assert_session_manifest_refreshed(&meta_path, created_at);
    h.shutdown().expect("shutdown");
}

/// Initial durable-session setup commits canonical existence before enabling
/// session diagnostics, so a manifest failure cannot create a diagnostic log.
#[test]
fn failed_initial_manifest_prevents_session_diagnostic_creation() {
    let td = TempDir::new().expect("tempdir");
    let state = td.path().join("state");
    let sessions_dir = tau_config::settings::sessions_dir_of(&state);
    let session_dir = sessions_dir.join("s1");
    let meta_path = session_dir.join("meta.json");
    path_std_fs::create_dir_all(&meta_path).expect("obstruct canonical manifest path");
    let obstruction = path_std_fs::read(&meta_path)
        .expect_err("the manifest path is a directory")
        .to_string();

    let error = echo_harness(&state)
        .err()
        .expect("manifest obstruction must fail startup");
    assert!(
        matches!(
            error,
            HarnessError::SessionStore(tau_core::SessionStoreError::Persistence(
                tau_core::PersistenceAdmissionError::Lifecycle(ref reason)
            )) if reason == &obstruction
        ),
        "unexpected startup error: {error}"
    );
    assert!(!session_dir.join("events.jsonl").exists());
}

/// A pending replay activation for a loaded durable agent refreshes session
/// retention even though it bypasses ordinary prompt submission.
#[test]
fn durable_replay_activation_extends_session_retention() {
    let td = TempDir::new().expect("tempdir");
    let mut h = echo_harness(td.path().join("state")).expect("harness");
    h.config.selected_model = Some("test/model".into());
    let cid = ensure_test_user_agent(&mut h);
    h.agent_runtime
        .agent_registry
        .agents
        .get_mut(&cid)
        .expect("loaded durable agent")
        .dispatch
        .pending_replay_activation = true;
    let (meta_path, created_at) = stale_prepared_session_manifest(&h);
    let capture = TraceCapture::default();
    let subscriber = tracing_subscriber::registry().with(TraceCaptureLayer {
        capture: capture.clone(),
    });
    tracing::subscriber::with_default(subscriber, || h.try_advance_queue());

    assert_session_manifest_refreshed(&meta_path, created_at);
    assert!(
        capture
            .events
            .lock()
            .expect("trace capture lock")
            .is_empty(),
        "replay activation session activity must not enter prompt-acceptance tracing"
    );
    h.shutdown().expect("shutdown");
}

/// Configured wait bounds must survive startup and govern semantic wait
/// registration.
#[test]
fn configured_input_wait_bounds_drive_wait_registration() {
    let td = TempDir::new().expect("tempdir");
    let state_dir = td.path().join("state");
    let config_dir = state_dir.join("config");
    path_std_fs::create_dir_all(&config_dir).expect("config directory");
    path_std_fs::write(
        config_dir.join("harness.yaml"),
        "wait_timeout_minimum_minutes: 7\nwait_timeout_maximum_minutes: 9\n",
    )
    .expect("configured wait bounds");

    let mut h = echo_harness(&state_dir).expect("start");
    let input_wait_arguments = CborValue::Map(vec![(
        CborValue::Text("timeout_minutes".to_owned()),
        CborValue::Integer(1.into()),
    )]);
    assert_eq!(h.input_wait_timeout_bounds().minimum().get(), 7);
    assert_eq!(h.input_wait_timeout_bounds().maximum().get(), 9);
    assert_eq!(
        path_crate_internal_tools::InternalToolHost::new(&mut h)
            .normalized_wait_timeout_minutes(&input_wait_arguments),
        Ok(Some(7))
    );

    let cid = ensure_test_user_agent(&mut h);
    let call = AgentToolCall {
        call_ref: None,
        id: "configured-wait-bounds".into(),
        name: ToolName::new("wait"),
        tool_type: tau_proto::ToolType::Function,
        arguments: input_wait_arguments,
    };
    seed_tools_running(&mut h, &cid, vec![call.id.clone()]);
    let now = path_std_time::Instant::now();
    h.handle_wait_tool_call_at(&cid, &call, ToolName::new("wait"), now)
        .expect("register configured input wait");
    assert_eq!(
        h.next_input_wait_deadline(),
        now.checked_add(path_std_time::Duration::from_secs(7 * 60))
    );
    h.shutdown().expect("shutdown");
}
fn completed_delegate(h: &mut Harness) -> AgentId {
    finish_delegate(h, false)
}

fn finish_delegate(h: &mut Harness, steered: bool) -> AgentId {
    finish_delegate_with_tool(h, steered, None)
}

fn finish_delegate_with_tool(h: &mut Harness, steered: bool, call: Option<&str>) -> AgentId {
    h.config.selected_model = Some("test/model".into());
    let _delegate_events = connect_test_tool(h, "conn-cold-delegate");
    let parent_cid = ensure_test_user_agent(h);
    let parent_agent_id = durable_agent_id_for_conversation(h, &parent_cid);
    h.tool_routing
        .tool_runtime
        .tool_agents
        .insert("cold-delegate-call".into(), parent_cid);

    let mut query = ext_query("q-cold-completed");
    query.tool_call_id = Some("cold-delegate-call".into());
    h.handle_start_agent_request(&crate::test_connection_id("conn-cold-delegate"), query)
        .expect("start worker");
    let worker_cid = ext_query_cid(h, "q-cold-completed").expect("worker conversation");
    let worker_agent_id = durable_agent_id_for_conversation(h, &worker_cid);
    let worker_prompt_id = h
        .prompt_coordination
        .prompt_runtime
        .agents
        .iter()
        .find_map(|(prompt_id, cid)| (cid == &worker_cid).then_some(prompt_id.clone()))
        .expect("worker prompt");
    if steered {
        h.publish_for_agent(
            &worker_cid,
            Event::AgentPromptSteered(tau_proto::AgentPromptSteered {
                internal_content: None,
                delayed: false,
                self_compaction_terminal: None,
                inference_activation: false,
                submission_source: tau_proto::PromptSubmissionSource::HumanUi,
                agent_id: worker_agent_id.clone(),
                text: "human steer".into(),
                trusted_internal_spans: Vec::new(),
                message_class: tau_proto::PromptMessageClass::User,
                internal_kind: None,
                ctx_id: None,
            }),
        );
    }
    let worker_prompt_id = if let Some(call) = call {
        let prompt = read_nth_prompt_created(h, 0);
        assert_eq!(prompt.agent_prompt_id, worker_prompt_id);
        let mut response =
            provider_tool_response(&prompt, call, "wait", CborValue::Map(Vec::new()));
        response.originator = h.agent_runtime.agent_registry.agents[&worker_cid]
            .identity
            .originator
            .clone();
        h.handle_provider_response_finished(response)
            .expect("worker tool");
        read_nth_prompt_created(h, 1).agent_prompt_id
    } else {
        worker_prompt_id
    };
    let mut completed = provider_text_response(
        &worker_prompt_id,
        worker_agent_id.clone(),
        "worker complete",
    );
    completed.originator = tau_proto::PromptOriginator::Extension {
        name: crate::test_extension_name("conn-cold-delegate"),
        query_id: "q-cold-completed".to_owned(),
    };
    h.handle_provider_response_finished(completed)
        .expect("complete worker");

    let worker = h
        .agent_runtime
        .agent_registry
        .agents
        .get(&worker_cid)
        .expect("detached worker");
    assert!(worker.identity.originator.is_user());
    assert!(worker.identity.source_connection.is_none());
    assert!(worker.identity.parent_tool_call_id.is_none());
    assert_eq!(
        h.agent_runtime
            .agent_registry
            .navigation_modes
            .get(&worker_agent_id),
        Some(&tau_proto::AgentNavigationMode::ActiveAuto)
    );
    let creation = h
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(worker_agent_id.as_str())
        .expect("worker journal")
        .into_iter()
        .find_map(|record| match record.event {
            Event::AgentStarted(started) => Some(started),
            _ => None,
        })
        .expect("worker creation");
    assert_eq!(creation.parent_agent.as_ref(), Some(&parent_agent_id));
    worker_agent_id
}
use tau_proto::LoadSessionAgentOutcome as Loaded;

use super::super::agent_unload::{directed_outcome, request};
use super::super::agent_unload_storage::{
    await_cold_storage, connect_operator, drive_storage_until, observe_facts, request_unload,
};

fn request_load(h: &mut Harness, id: &AgentId, key: &str) {
    h.handle_client_message(
        &crate::test_connection_id("operator"),
        HarnessInputMessage::LoadSessionAgent(tau_proto::LoadSessionAgent {
            request_id: key.into(),
            session_id: h.session_runtime.current_session_id.clone(),
            agent_id: id.clone(),
        }),
    )
    .expect("load request");
}

fn load_result(frames: &Arc<Mutex<Vec<RoutedFrame>>>, key: &str) -> Option<Loaded> {
    frames
        .lock()
        .expect("frames")
        .iter()
        .find_map(|frame| match &frame.frame {
            HarnessOutputMessage::LoadSessionAgentResult(result)
                if result.request.request_id == key =>
            {
                Some(result.outcome)
            }
            _ => None,
        })
}

#[test]
fn operator_reload_starts_fresh_catalog_even_with_matching_response_history() {
    let td = TempDir::new().expect("tempdir");
    let mut h = echo_harness(td.path()).expect("start");
    for info in h.provider_runtime.model_info.values_mut() {
        info.tags
            .push(tau_proto::ModelTag::new("tools:incremental"));
    }
    let shutdown = ToolName::new("shutdown");
    for role in h.config.available_roles.values_mut() {
        role.enable_tools.push(shutdown.clone());
    }
    let id = completed_delegate(&mut h);
    let role = h.role_name_for_agent_id(&id);
    let submit = |h: &mut Harness, index| {
        h.dispatch_prompt_for_agent(&id, PendingPrompt::user(format!("task {index}")))
            .expect("dispatch");
        read_nth_prompt_created(h, index)
    };
    let first = submit(&mut h, 1);
    assert!(first.tools.iter().any(|t| t.name == shutdown));
    let mut response = provider_text_response(&first.agent_prompt_id, id.clone(), "done");
    response.provider_response_id = Some("resp_parent".into());
    h.handle_provider_response_finished(response)
        .expect("finish");
    let frames = connect_operator(&mut h);
    request_unload(&mut h, &request(id.clone()));
    let mut enable_tools = h.config.available_roles[&role].enable_tools.clone();
    enable_tools.retain(|t| t != &shutdown);
    h.handle_ui_role_update(
        &crate::test_connection_id("operator"),
        tau_proto::UiRoleUpdate {
            role,
            action: tau_proto::UiRoleUpdateAction::SetEnableTools { enable_tools },
        },
    )
    .expect("update role");
    request_load(&mut h, &id, "load");
    drive_storage_until(&mut h, |_| load_result(&frames, "load").is_some());
    assert_eq!(load_result(&frames, "load"), Some(Loaded::Loaded));
    let next = submit(&mut h, 2);
    assert_eq!(first.system_prompt, next.system_prompt);
    assert!(next.context.blocks.starts_with(&first.context.blocks));
    assert!(next.context.blocks.iter().any(|block| matches!(
        block,
        tau_proto::ContextBlock::AssistantResponse(response)
            if response.provider_response_id.as_deref() == Some("resp_parent")
    )));
    assert!(!super::super::lifecycle::prompt_context_contains(
        &next,
        "<tool_availability"
    ));
    assert!(!next.tools.iter().any(|t| t.name == shutdown));
    assert!(
        h.resolve_enabled_tool_spec_for_prompt(&shutdown, &next.agent_prompt_id)
            .is_none()
    );
    h.shutdown().expect("shutdown");
}

#[test]
fn resumed_metadata_requests_share_the_operator_reload_writer() {
    let td = TempDir::new().expect("tempdir");
    let mut h = echo_harness(td.path()).expect("start");
    let id = completed_delegate(&mut h);
    let frames = connect_operator(&mut h);
    let unload = request(id.clone());
    request_unload(&mut h, &unload);
    assert_eq!(
        directed_outcome(&frames, &unload),
        Some(tau_proto::UnloadSessionAgentOutcome::Unloaded)
    );
    h.shutdown().expect("shutdown");
    drop(h);

    let mut h =
        echo_harness_with_start_reason("s1", td.path(), tau_proto::SessionStartReason::Resume)
            .expect("resume");
    let frames = connect_operator(&mut h);
    let writer = crate::test_connection_id("writer");
    let _writer_frames =
        connect_ready_configured_extension(&mut h, "writer", "writer", tau_proto::ClientKind::Tool);
    let unset = |key: &str| tau_proto::AgentMetadataUnset {
        agent_id: id.clone(),
        key: tau_proto::AgentMetadataKey::new(key),
    };
    h.handle_extension_event_inner(&writer, Event::AgentMetadataUnsetRequest(unset("")))
        .expect("invalid request");
    assert!(
        !h.session_runtime
            .agent_store
            .has_managed_persistence_lease(&id)
    );

    let set = tau_proto::AgentMetadataSet {
        agent_id: id.clone(),
        key: tau_proto::AgentMetadataKey::new("test"),
        value: CborValue::Text("before load".into()),
        mutation_id: None,
        inheritable: false,
    };
    let observer = observe_facts(
        &mut h,
        vec![
            EventSelector::Exact(tau_proto::EventName::AGENT_METADATA_SET),
            EventSelector::Exact(tau_proto::EventName::SESSION_AGENT_LOADED),
            EventSelector::Exact(tau_proto::EventName::AGENT_METADATA_UNSET),
        ],
    );
    h.handle_extension_event_inner(&writer, Event::AgentMetadataSetRequest(set.clone()))
        .expect("set");
    request_load(&mut h, &id, "load");
    h.handle_extension_event_inner(&writer, Event::AgentMetadataUnsetRequest(unset("test")))
        .expect("unset");
    drive_storage_until(&mut h, |h| {
        load_result(&frames, "load").is_some() && !h.has_queued_retired_work(&id)
    });
    assert_eq!(load_result(&frames, "load"), Some(Loaded::Loaded));
    let delivered: Vec<_> = observer
        .lock()
        .expect("frames")
        .iter()
        .filter_map(|frame| match &frame.frame {
            HarnessOutputMessage::Deliver(delivery) => match delivery.event() {
                Event::AgentMetadataSet(first) if first == &set => Some("set"),
                Event::SessionAgentLoaded(load) if load.agent_id == id => Some("load"),
                Event::AgentMetadataUnset(last) if last == &unset("test") => Some("unset"),
                _ => None,
            },
            _ => None,
        })
        .collect();
    assert_eq!(delivered, ["set", "load", "unset"]);
    h.shutdown().expect("shutdown");
}

#[test]
fn operator_reload_completed_delegate_before_release_and_after_restart() {
    for restart in [false, true] {
        let td = TempDir::new().expect("tempdir");
        let sp = td.path().join("state");
        let mut h = echo_harness(&sp).expect("start");
        let id = completed_delegate(&mut h);
        let mut frames = connect_operator(&mut h);
        let unload = request(id.clone());
        request_unload(&mut h, &unload);
        assert_eq!(
            directed_outcome(&frames, &unload),
            Some(tau_proto::UnloadSessionAgentOutcome::Unloaded)
        );
        if restart {
            h.shutdown().expect("shutdown");
            drop(h);
            h = echo_harness_with_start_reason("s1", &sp, tau_proto::SessionStartReason::Resume)
                .expect("resume");
            frames = connect_operator(&mut h);
        }
        request_load(&mut h, &id, "load");
        request_load(&mut h, &id, "dup");
        assert_eq!(load_result(&frames, "dup"), Some(Loaded::Busy));
        drive_storage_until(&mut h, |_| load_result(&frames, "load").is_some());
        assert_eq!(load_result(&frames, "load"), Some(Loaded::Loaded));
        request_load(&mut h, &id, "again");
        assert_eq!(load_result(&frames, "again"), Some(Loaded::AlreadyLoaded));
        let registry = &h.agent_runtime.agent_registry;
        assert_eq!(
            registry.navigation_modes[&id],
            tau_proto::AgentNavigationMode::Active
        );
        let worker = &registry.agents[&registry.agent_routes[&id]];
        assert!(worker.identity.originator.is_user());
        assert!(worker.dispatch.next_prompt_index > 0);
        assert!(!h.agent_has_accepted_work(&id, &id));
        let history = h
            .session_runtime
            .agent_store
            .snapshot_agent_events_for_test(id.as_str())
            .expect("journal");
        assert_eq!(
            history
                .iter()
                .filter(|r| matches!(r.event, Event::AgentInferenceDispatchStarted(_)))
                .count(),
            1
        );
        h.shutdown().expect("shutdown");
    }
}

#[test]
fn operator_reload_refuses_locked_missing_and_rejected_membership() {
    let td = TempDir::new().expect("tempdir");
    let mut h = echo_harness(td.path()).expect("start");
    let id = completed_delegate(&mut h);
    let frames = connect_operator(&mut h);
    request_unload(&mut h, &request(id.clone()));
    await_cold_storage(&mut h, &id);
    let dir = h.session_runtime.agent_store.agents_dir().join(id.as_str());
    let lock = path_std_fs::OpenOptions::new()
        .write(true)
        .open(dir.join("lock"))
        .expect("lock");
    lock.try_lock_exclusive().expect("exclusive");
    request_load(&mut h, &id, "locked");
    await_cold_storage(&mut h, &id);
    assert_eq!(load_result(&frames, "locked"), Some(Loaded::JournalLocked));
    drop(lock);
    let journal = dir.join("events.cbor");
    let backup = dir.join("hidden");
    std::fs::rename(&journal, &backup).expect("hide");
    request_load(&mut h, &id, "missing");
    await_cold_storage(&mut h, &id);
    assert_eq!(
        load_result(&frames, "missing"),
        Some(Loaded::JournalMissing)
    );
    std::fs::rename(&backup, &journal).expect("restore");
    use super::super::agent_unload_storage::{intercept, reply};
    let _interceptor = intercept(
        &mut h,
        vec![EventSelector::Exact(
            tau_proto::EventName::SESSION_AGENT_LOADED,
        )],
    );
    request_load(&mut h, &id, "rejected");
    drive_storage_until(&mut h, |h| {
        h.runtime_io.publication.pending_intercept.is_some()
    });
    reject_next_semantic_admission(&h);
    reply(&mut h, None);
    await_cold_storage(&mut h, &id);
    assert_eq!(
        load_result(&frames, "rejected"),
        Some(Loaded::TransitionRejected)
    );
    assert!(!h.agent_runtime.agent_registry.agents.contains_key(&id));
    assert!(!h.agent_runtime.agent_registry.roster_loaded.contains(&id));
    assert!(!h.history_load_is_pending(&id));
    h.shutdown().expect("shutdown");
}

#[test]
fn operator_reload_failed_discovery_reports_runtime_unavailable_after_commit() {
    let td = TempDir::new().expect("tempdir");
    let mut h = echo_harness(td.path()).expect("start");
    let id = completed_delegate(&mut h);
    let frames = connect_operator(&mut h);
    request_unload(&mut h, &request(id.clone()));
    await_cold_storage(&mut h, &id);
    h.handle_client_message(
        &crate::test_connection_id("operator"),
        HarnessInputMessage::Subscribe(Subscribe {
            historical_selectors: vec![EventSelector::Exact(tau_proto::EventName::AGENT_STARTED)],
            live_selectors: vec![EventSelector::Exact(
                tau_proto::EventName::AGENT_RUNTIME_UNAVAILABLE,
            )],
        }),
    )
    .expect("subscribe");
    drive_harness_until_history_complete(&mut h);
    // Membership commits, but discovery is retained for a capacity wake.
    let owner = h
        .session_runtime
        .persistence_owner
        .as_ref()
        .expect("owner")
        .clone();
    // Park the exact discovery append so unrelated metadata cannot consume
    // the injected failure during asynchronous reload.
    use super::super::agent_unload_storage::{intercept, reply};
    let _interceptor = intercept(
        &mut h,
        vec![EventSelector::Exact(
            tau_proto::EventName::AGENT_INITIALIZATION_CONTEXT_SET,
        )],
    );
    request_load(&mut h, &id, "load");
    drive_storage_until(&mut h, |h| {
        h.runtime_io.publication.pending_intercept.is_some()
    });
    reject_next_semantic_admission(&h);
    reply(&mut h, None);
    assert!(
        h.prompt_coordination.context_discovery.pending_agents[&id]
            .retained_install
            .is_some()
    );
    assert_eq!(load_result(&frames, "load"), None);
    let lease = h
        .session_runtime
        .agent_store
        .managed_persistence_lease(&id)
        .expect("active lease");
    owner
        .release(&[lease], Duration::from_secs(5))
        .expect("invalidate writer");
    h.retry_capacity_rejected_discovery_installs();
    assert_eq!(load_result(&frames, "load"), Some(Loaded::DiscoveryFailed));
    request_load(&mut h, &id, "again");
    assert_eq!(
        load_result(&frames, "again"),
        Some(Loaded::AgentUnavailable)
    );
    assert!(h.agent_runtime.agent_registry.roster_loaded.contains(&id));
    assert!(
        !h.agent_runtime
            .agent_registry
            .agent_routes
            .contains_key(&id)
    );
    let frames = frames.lock().expect("frames");
    let seen = frames
        .iter()
        .filter_map(|f| match &f.frame {
            HarnessOutputMessage::LoadSessionAgentResult(result)
                if result.request.request_id == "load" =>
            {
                Some("result")
            }
            output => match output.delivered_event() {
                Some(Event::AgentStarted(started)) if started.agent_id == id => Some("started"),
                Some(Event::AgentRuntimeUnavailable(unavailable)) if unavailable.agent_id == id => {
                    Some("unavailable")
                }
                _ => None,
            },
        })
        .collect::<Vec<_>>();
    assert_eq!(seen, ["started", "unavailable", "result"]);
}

fn finish_message_wake(h: &mut Harness, id: &AgentId) {
    let cid = &h.agent_runtime.agent_registry.agent_routes[id];
    let prompt = h
        .prompt_coordination
        .prompt_runtime
        .agents
        .iter()
        .find_map(|(prompt, agent)| (agent == cid).then_some(prompt.clone()))
        .expect("message wake");
    h.handle_provider_response_finished(provider_text_response(&prompt, id.clone(), "reply"))
        .expect("finish message");
}

fn complete_delegate_message(h: &mut Harness, id: &AgentId) {
    use super::super::cli_messaging::{caller, deliver};
    let (connection, _reader) = caller(h);
    deliver(h, &connection, id.clone(), false);
    finish_message_wake(h, id);
    h.handle_disconnect(&connection);
    let mut events = h
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(id.as_str())
        .expect("journal");
    let Event::AgentStarted(started) = events[0].event.clone() else {
        panic!("creation")
    };
    let initial = events
        .iter_mut()
        .find_map(|record| match &mut record.event {
            Event::ProviderResponseFinished(response) => Some(response),
            _ => None,
        })
        .expect("initial response");
    let owner = std::mem::replace(&mut initial.originator, tau_proto::PromptOriginator::User);
    assert!(!Harness::journal_proves_completed_start_agent_worker(
        &events,
        Some(&started),
        &owner
    ));
}

#[test]
fn idle_delegate_reload_distinguishes_steering_from_internal_notices() {
    for steered in [true, false] {
        let td = TempDir::new().expect("tempdir");
        let mut h = echo_harness(td.path()).expect("start");
        let id = finish_delegate(&mut h, steered);
        if !steered {
            let cid = h.agent_runtime.agent_registry.agent_routes[&id].clone();
            h.publish_for_agent(
                &cid,
                Event::AgentPromptSubmitted(tau_proto::AgentPromptSubmitted {
                    internal_content: None,
                    delayed: false,
                    inference_activation: false,
                    agent_id: id.clone(),
                    text: "passive notice".into(),
                    trusted_internal_spans: Vec::new(),
                    message_class: tau_proto::PromptMessageClass::Internal,
                    internal_kind: None,
                    originator: tau_proto::PromptOriginator::User,
                    submission_source: tau_proto::PromptSubmissionSource::HarnessInternal,
                    display_name: None,
                    ctx_id: None,
                }),
            );
        }
        let frames = connect_operator(&mut h);
        let unload = request(id.clone());
        request_unload(&mut h, &unload);
        assert_eq!(
            directed_outcome(&frames, &unload),
            Some(tau_proto::UnloadSessionAgentOutcome::Unloaded)
        );
        request_load(&mut h, &id, "load");
        drive_storage_until(&mut h, |_| load_result(&frames, "load").is_some());
        assert_eq!(
            load_result(&frames, "load"),
            Some(if steered {
                Loaded::Unsettled
            } else {
                Loaded::Loaded
            })
        );
        h.shutdown().expect("shutdown");
    }
}

/// Exercise the actual journal reader, durable membership and explicit
/// load path; no sleeping through an artificial grace interval.
#[test]
fn idle_delegate_warm_and_restored_retire_only_after_fresh_grace() {
    for (restart, message) in [(false, false), (true, false), (false, true), (true, true)] {
        let td = TempDir::new().expect("tempdir");
        let sp = td.path().join("state");
        let mut h = echo_harness(&sp).expect("start");
        let id = completed_delegate(&mut h);
        if message {
            complete_delegate_message(&mut h, &id);
        }
        if restart {
            h.shutdown().expect("shutdown");
            drop(h);
            h = echo_harness_with_start_reason("s1", &sp, tau_proto::SessionStartReason::Resume)
                .expect("resume");
        }
        let frames = connect_operator(&mut h);
        let now = path_std_time::Instant::now();
        let grace = h
            .config
            .accepted_harness_settings
            .agent_idle_unload()
            .expect("enabled");
        h.maintain_idle_delegates(now);
        h.maintain_idle_delegates(now + grace - path_std_time::Duration::from_millis(1));
        assert!(h.agent_runtime.agent_registry.roster_loaded.contains(&id));
        assert_eq!(
            h.runtime_io.delegates.next(),
            Some(now + grace),
            "restart={restart}"
        );
        h.maintain_idle_delegates(now + grace);
        drive_harness_until_history_complete(&mut h);
        assert!(h.agent_runtime.agent_registry.roster_loaded.contains(&id));
        h.maintain_idle_delegates(now + grace + path_std_time::Duration::from_secs(1));
        assert!(
            !h.agent_runtime.agent_registry.roster_loaded.contains(&id),
            "restart={restart}"
        );
        assert!(h.runtime_io.delegates.next().is_none());
        assert!(
            !h.agent_runtime
                .agent_watch
                .reverse
                .contains_key(id.as_str())
        );
        assert!(
            !frames
                .lock()
                .expect("frames")
                .iter()
                .any(|f| matches!(f.frame, HarnessOutputMessage::UnloadSessionAgentResult(_)))
        );
        request_load(&mut h, &id, "after-auto");
        drive_storage_until(&mut h, |_| load_result(&frames, "after-auto").is_some());
        assert_eq!(load_result(&frames, "after-auto"), Some(Loaded::Loaded));
        assert!(h.runtime_io.delegates.next().is_none());
        assert!(!h.agent_has_accepted_work(&id, &id));
        let observed = now + grace * 3;
        h.maintain_idle_delegates(observed);
        assert_eq!(
            h.agent_runtime.agent_registry.navigation_modes[&id],
            tau_proto::AgentNavigationMode::Active
        );
        h.write_loaded_agent_navigation_mode(&id, tau_proto::AgentNavigationMode::ActiveAuto)
            .expect("return to automatic retirement");
        h.maintain_idle_delegates(observed);
        let expiry = observed + grace;
        h.maintain_idle_delegates(expiry - path_std_time::Duration::from_millis(1));
        assert_eq!(h.runtime_io.delegates.next(), Some(expiry));
        assert!(
            h.agent_runtime
                .agent_registry
                .agent_routes
                .contains_key(&id)
        );
        h.maintain_idle_delegates(expiry);
        drive_harness_until_history_complete(&mut h);
        h.maintain_idle_delegates(expiry + path_std_time::Duration::from_secs(1));
        assert!(
            !h.agent_runtime
                .agent_registry
                .agent_routes
                .contains_key(&id)
        );
        assert!(!h.agent_runtime.agent_registry.roster_loaded.contains(&id));
        h.shutdown().expect("shutdown");
    }
}

/// A whole lease can settle between proof completion and reservation.
#[test]
fn idle_delegate_lease_interrupts_grace_and_invalidates_proof() {
    use tau_proto::ActivityLeaseAction::{Acquire, Release};
    use tau_proto::ExtActivityLeaseRequest;
    let td = TempDir::new().expect("tempdir");
    let mut h = echo_harness(td.path()).expect("start");
    let id = completed_delegate(&mut h);
    connect_ready_configured_extension(&mut h, "owner", "owner", tau_proto::ClientKind::Tool);
    let lease = |h: &mut Harness, action| {
        h.handle_extension_event_inner(
            &crate::test_connection_id("owner"),
            Event::ExtActivityLeaseRequest(ExtActivityLeaseRequest {
                session_id: h.session_runtime.current_session_id.clone(),
                operation_id: "job".to_owned(),
                action,
            }),
        )
        .expect("lease");
    };
    let now = path_std_time::Instant::now();
    let grace = h
        .config
        .accepted_harness_settings
        .agent_idle_unload()
        .expect("enabled");
    let tick = path_std_time::Duration::from_secs(1);
    h.maintain_idle_delegates(now);
    h.maintain_idle_delegates(now + grace);
    drive_harness_until_history_complete(&mut h);
    lease(&mut h, Acquire);
    assert!(h.activity_lease_held());
    lease(&mut h, Release);
    let observed = now + grace + tick;
    h.maintain_idle_delegates(observed);
    let expiry = observed + grace;
    h.maintain_idle_delegates(expiry - tick);
    assert_eq!(h.runtime_io.delegates.next(), Some(expiry));
    h.maintain_idle_delegates(expiry);
    assert!(h.agent_runtime.agent_registry.roster_loaded.contains(&id));
    drive_harness_until_history_complete(&mut h);
    lease(&mut h, Acquire); // retired ID: rejection cannot restart grace
    assert!(!h.activity_lease_held());
    h.maintain_idle_delegates(expiry + tick);
    assert!(!h.agent_runtime.agent_registry.roster_loaded.contains(&id));
    h.shutdown().expect("shutdown");
}

#[test]
fn idle_delegate_disabled_never_schedules() {
    let td = TempDir::new().expect("tempdir");
    let mut h = echo_harness(td.path()).expect("start");
    h.config.accepted_harness_settings.agent_idle_unload = None;
    let _id = completed_delegate(&mut h);
    assert!(h.runtime_io.delegates.next().is_none());
    h.shutdown().expect("shutdown");
}

#[test]
fn idle_delegate_ignores_stale_expiry_and_respects_live_obligations() {
    let td = TempDir::new().expect("tempdir");
    let mut h = echo_harness(td.path()).expect("start");
    let id = completed_delegate(&mut h);
    let cid = h.agent_runtime.agent_registry.agent_routes[&id].clone();
    let mut now = path_std_time::Instant::now();
    let grace = h
        .config
        .accepted_harness_settings
        .agent_idle_unload()
        .expect("enabled");
    h.maintain_idle_delegates(now);
    now += grace;
    h.maintain_idle_delegates(now);
    drive_harness_until_history_complete(&mut h);
    let source = crate::test_connection_id("timer");
    h.agent_runtime
        .agent_runtime_indicators
        .entry(source.clone())
        .or_default()
        .insert(
            id.clone(),
            [tau_proto::AgentRuntimeIndicator::TimerScheduled]
                .into_iter()
                .collect(),
        );
    now += path_std_time::Duration::from_secs(1);
    h.maintain_idle_delegates(now);
    assert!(h.agent_runtime.agent_registry.roster_loaded.contains(&id));
    h.clear_agent_runtime_indicators_for_source(&source);
    h.maintain_idle_delegates(now);
    now += grace - path_std_time::Duration::from_millis(1);
    h.maintain_idle_delegates(now);
    assert_eq!(
        h.runtime_io.delegates.next(),
        Some(now + path_std_time::Duration::from_millis(1))
    );
    for mode in [
        tau_proto::AgentNavigationMode::Active,
        tau_proto::AgentNavigationMode::Suspended,
    ] {
        h.write_loaded_agent_navigation_mode(&id, mode)
            .expect("navigation");
        now += grace;
        h.maintain_idle_delegates(now);
        assert!(h.agent_runtime.agent_registry.roster_loaded.contains(&id));
    }
    h.write_loaded_agent_navigation_mode(&id, tau_proto::AgentNavigationMode::ActiveAuto)
        .expect("auto");
    h.maintain_idle_delegates(now);
    h.agent_runtime
        .agent_watch
        .forward
        .entry(id.to_string())
        .or_default()
        .insert("main".to_string());
    now += grace;
    h.maintain_idle_delegates(now);
    assert!(!h.delegate_history_pending());
    h.agent_runtime.agent_watch.forward.remove(id.as_str());
    h.agent_runtime
        .agent_registry
        .agents
        .get_mut(&cid)
        .expect("delegate")
        .dispatch
        .pending_replay_activation = true;
    now += grace;
    h.maintain_idle_delegates(now);
    assert!(!h.delegate_history_pending());
    h.agent_runtime
        .agent_registry
        .agents
        .get_mut(&cid)
        .expect("delegate")
        .dispatch
        .pending_replay_activation = false;
    now += grace;
    h.maintain_idle_delegates(now);
    now += grace;
    h.maintain_idle_delegates(now);
    drive_harness_until_history_complete(&mut h);
    reject_next_semantic_admission(&h);
    now += path_std_time::Duration::from_secs(1);
    h.maintain_idle_delegates(now);
    assert!(h.agent_runtime.agent_registry.roster_loaded.contains(&id));
    assert!(
        !h.agent_runtime.agent_registry.agents[&cid]
            .dispatch
            .terminating
    );
    assert!(
        !h.agent_runtime
            .agent_watch
            .expected_unloads
            .contains(id.as_str())
    );
    now += path_std_time::Duration::from_secs(1);
    h.maintain_idle_delegates(now);
    h.maintain_idle_delegates(now + grace - path_std_time::Duration::from_millis(1));
    assert_eq!(h.runtime_io.delegates.next(), Some(now + grace));
    h.shutdown().expect("shutdown");
}

fn park_delegate_event(h: &mut Harness, event: tau_proto::EventName) {
    connect_ready_configured_extension(
        h,
        "interceptor",
        "interceptor",
        tau_proto::ClientKind::Tool,
    );
    h.handle_extension_event(
        "interceptor",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(event)],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("register interceptor");
}

fn release_delegate_event(h: &mut Harness) {
    h.handle_extension_event(
        "interceptor",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(None),
        })),
    )
    .expect("release event");
}

#[test]
fn idle_delegate_respects_parked_and_committed_peer_lanes() {
    use super::super::channel_route::control;
    use super::super::main_agent::seed_test_peer;
    let td = TempDir::new().expect("tempdir");
    let mut h = echo_harness(td.path()).expect("start");
    configure_main_role(&mut h, "engineer");
    let main = h.ensure_main_agent().expect("main").expect("available");
    let id = completed_delegate(&mut h);
    let mut now = path_std_time::Instant::now();
    let grace = h
        .config
        .accepted_harness_settings
        .agent_idle_unload()
        .expect("enabled");
    h.maintain_idle_delegates(now);
    park_delegate_event(&mut h, tau_proto::EventName::SESSION_PEER_LANE_CHANGED);
    control(
        &mut h,
        &main,
        serde_json::json!({
            "operation":"deny", "source":"&reports/@owner", "target":id, "purpose":"No sends"
        }),
    );
    assert!(h.runtime_io.publication.pending_intercept.is_some());
    now += grace;
    h.maintain_idle_delegates(now);
    assert!(!h.delegate_history_pending());
    now += path_std_time::Duration::from_secs(1);
    h.maintain_idle_delegates(now);
    assert!(
        h.agent_runtime
            .agent_registry
            .pending_operator_unloads
            .is_empty()
    );
    assert!(h.agent_runtime.agent_registry.roster_loaded.contains(&id));
    release_delegate_event(&mut h);
    assert!(h.peer_lanes()[0].denied());
    finish_message_wake(&mut h, &id);

    // Committed denial releases the target. Positive delegation must
    // still win even when the history reader already finished.
    now += grace;
    h.maintain_idle_delegates(now);
    now += grace;
    h.maintain_idle_delegates(now);
    drive_harness_until_history_complete(&mut h);
    assert!(
        h.runtime_io.delegates.next().expect("ready")
            <= now + path_std_time::Duration::from_secs(1)
    );
    seed_test_peer(&mut h, &"other".parse().expect("peer"), Some(&id), true);
    now += path_std_time::Duration::from_secs(1);
    h.maintain_idle_delegates(now);
    assert!(h.agent_runtime.agent_registry.roster_loaded.contains(&id));
    assert!(
        h.agent_runtime
            .agent_registry
            .pending_operator_unloads
            .is_empty()
    );
    h.shutdown().expect("shutdown");
}

#[test]
fn idle_delegate_reservation_blocks_racing_operator() {
    let td = TempDir::new().expect("tempdir");
    let mut h = echo_harness(td.path()).expect("start");
    let id = completed_delegate(&mut h);
    let frames = connect_operator(&mut h);
    park_delegate_event(&mut h, tau_proto::EventName::SESSION_AGENT_UNLOADED);
    let now = path_std_time::Instant::now();
    let grace = h
        .config
        .accepted_harness_settings
        .agent_idle_unload()
        .expect("enabled");
    h.maintain_idle_delegates(now);
    h.maintain_idle_delegates(now + grace);
    drive_harness_until_history_complete(&mut h);
    h.maintain_idle_delegates(now + grace + path_std_time::Duration::from_secs(1));
    assert!(h.runtime_io.publication.pending_intercept.is_some());
    let unload = request(id.clone());
    request_unload(&mut h, &unload);
    assert_eq!(
        directed_outcome(&frames, &unload),
        Some(tau_proto::UnloadSessionAgentOutcome::AlreadyUnloading)
    );
    let held = now + grace * 2 + path_std_time::Duration::from_secs(2);
    h.maintain_idle_delegates(held);
    reject_next_semantic_admission(&h);
    release_delegate_event(&mut h);
    assert!(h.agent_runtime.agent_registry.roster_loaded.contains(&id));
    let observed = held + path_std_time::Duration::from_secs(1);
    h.maintain_idle_delegates(observed);
    let expiry = observed + grace;
    h.maintain_idle_delegates(expiry - path_std_time::Duration::from_millis(1));
    assert_eq!(h.runtime_io.delegates.next(), Some(expiry));
    assert!(
        h.agent_runtime
            .agent_registry
            .pending_operator_unloads
            .is_empty()
    );
    h.maintain_idle_delegates(expiry);
    drive_harness_until_history_complete(&mut h);
    h.maintain_idle_delegates(expiry + path_std_time::Duration::from_secs(1));
    assert!(h.runtime_io.publication.pending_intercept.is_some());
    release_delegate_event(&mut h);
    assert!(!h.agent_runtime.agent_registry.roster_loaded.contains(&id));
    h.shutdown().expect("shutdown");
}

#[test]
fn idle_delegate_human_steering_before_detachment_protects_across_restart() {
    let td = TempDir::new().expect("tempdir");
    let sp = td.path().join("state");
    let mut h = echo_harness(&sp).expect("start");
    let id = finish_delegate(&mut h, true);
    assert!(
        h.session_runtime
            .agent_store
            .snapshot_agent_events_for_test(id.as_str())
            .expect("journal")
            .iter()
            .any(|r| matches!(r.event, Event::AgentPromptSteered(_)))
    );
    assert!(h.runtime_io.delegates.next().is_none());
    h.shutdown().expect("shutdown");
    drop(h);
    let mut h = echo_harness_with_start_reason("s1", &sp, tau_proto::SessionStartReason::Resume)
        .expect("resume");
    assert!(
        h.agent_runtime
            .agent_registry
            .agent_routes
            .contains_key(&id)
    );
    assert!(h.runtime_io.delegates.next().is_none());
    h.shutdown().expect("shutdown");
}

#[test]
fn reload_delegate_after_restart_distinguishes_reused_call_id() {
    let td = TempDir::new().expect("tempdir");
    let sp = td.path().join("state");
    let mut h = echo_harness(&sp).expect("start");
    let worker = finish_delegate_with_tool(&mut h, false, Some("shared"));
    connect_operator(&mut h);
    request_unload(&mut h, &request(worker.clone()));
    await_cold_storage(&mut h, &worker);
    h.shutdown().expect("shutdown");
    drop(h);
    let mut h = echo_harness_with_start_reason("s1", &sp, tau_proto::SessionStartReason::Resume)
        .expect("resume");
    let frames = connect_operator(&mut h);
    let selectors = vec![
        EventSelector::Exact(tau_proto::EventName::PROVIDER_TOOL_ERROR),
        EventSelector::Exact(tau_proto::EventName::TOOL_ERROR),
    ];
    let subscribe = |h: &mut Harness| {
        h.complete_subscription(
            &crate::test_connection_id("operator"),
            selectors.clone(),
            selectors.clone(),
        )
        .expect("subscribe");
        drive_harness_until_history_complete(h);
    };
    subscribe(&mut h);
    h.submit_user_prompt(test_session_id("s1"), "reuse".to_owned())
        .expect("main prompt");
    let prompt = read_nth_prompt_created(&h, 0);
    h.handle_provider_response_finished(provider_tool_response(
        &prompt,
        "shared",
        "wait",
        CborValue::Map(Vec::new()),
    ))
    .expect("main tool");
    subscribe(&mut h);
    request_load(&mut h, &worker, "load");
    drive_storage_until(&mut h, |_| load_result(&frames, "load").is_some());
    assert_eq!(load_result(&frames, "load"), Some(Loaded::Loaded));
    let seen = frames
        .lock()
        .expect("frames")
        .iter()
        .filter_map(|frame| {
            let HarnessOutputMessage::Deliver(delivery) = &frame.frame else {
                return None;
            };
            match delivery.event.as_ref() {
                Event::ToolError(error)
                    if !delivery.replay && error.call_id.as_str() == "shared" =>
                {
                    Some(delivery.agent_observation)
                }
                Event::ProviderToolError(error)
                    if delivery.replay && error.call_id.as_str() == "shared" =>
                {
                    Some(delivery.agent_observation)
                }
                _ => None,
            }
        })
        .collect::<Vec<_>>();
    assert!(
        matches!(seen.as_slice(),[Some(live),Some(replayed),Some(other)] if live==replayed && live!=other),
        "{seen:?}"
    );
    h.shutdown().expect("shutdown");
}

fn timed_delegate(h: &mut Harness) -> (AgentId, tau_proto::AgentPromptId) {
    let id = completed_delegate(h);
    connect_ready_configured_extension(h, "utils-ext", "utils-ext", tau_proto::ClientKind::Tool);
    h.handle_extension_event(
        "utils-ext",
        TestProtocolItem::Event(Event::ExtInternalPromptSubmitRequest(
            tau_proto::ExtInternalPromptSubmitRequest {
                delivery_delay: Some(Duration::ZERO),
                agent_id: id.clone(),
                content: tau_proto::InternalPromptContent::Notice(
                    tau_proto::ContextNotice::builder("timer fired"),
                ),
                ctx_id: Some("timer:wake:1".to_owned()),
                activation_kind: Some(tau_proto::InternalPromptActivationKind::Timer),
            },
        )),
    )
    .expect("submit timer");
    let cid = &h.agent_runtime.agent_registry.agent_routes[&id];
    let prompt = h
        .prompt_coordination
        .prompt_runtime
        .agents
        .iter()
        .find_map(|(p, c)| (c == cid).then_some(p.clone()))
        .expect("timer dispatched");
    assert!(event_log_contains_any_source(h, |event| matches!(event,
        Event::AgentInferenceDispatchStarted(d) if d.agent_prompt_id == prompt)));
    (id, prompt)
}

fn canceled_delegate(h: &mut Harness) -> AgentId {
    let (id, prompt) = timed_delegate(h);
    h.handle_cancel_prompt(
        &crate::test_connection_id("operator"),
        &tau_proto::UiCancelPrompt {
            session_id: test_session_id("s1"),
            target_agent_id: Some(id.clone()),
            agent_prompt_id: Some(prompt.clone()),
        },
    );
    assert!(event_log_contains_any_source(h, |event| matches!(event,
        Event::AgentPromptTerminated(t) if t.agent_prompt_id == prompt
            && t.reason == tau_proto::AgentPromptTerminationReason::Canceled)));
    let cid = &h.agent_runtime.agent_registry.agent_routes[&id];
    assert!(!h.agent_has_accepted_work(cid, &id));
    id
}

#[test]
fn canceled_delegate_operator_load_requires_latest_completion() {
    let td = TempDir::new().expect("tempdir");
    let mut h = echo_harness(td.path()).expect("start");
    let frames = connect_operator(&mut h);
    let id = canceled_delegate(&mut h);
    let unload = request(id.clone());
    request_unload(&mut h, &unload);
    assert_eq!(
        directed_outcome(&frames, &unload),
        Some(tau_proto::UnloadSessionAgentOutcome::Unloaded)
    );
    request_load(&mut h, &id, "load");
    drive_storage_until(&mut h, |_| load_result(&frames, "load").is_some());
    assert_eq!(load_result(&frames, "load"), Some(Loaded::Unsettled));
    h.shutdown().expect("shutdown");
}

#[test]
fn canceled_delegate_survives_idle_grace_warm_and_resumed() {
    for restart in [false, true] {
        let td = TempDir::new().expect("tempdir");
        let sp = td.path().join("state");
        let mut h = echo_harness(&sp).expect("start");
        let _frames = connect_operator(&mut h);
        let id = canceled_delegate(&mut h);
        if restart {
            h.shutdown().expect("shutdown");
            drop(h);
            h = echo_harness_with_start_reason("s1", &sp, tau_proto::SessionStartReason::Resume)
                .expect("resume");
        }
        assert!(
            h.agent_runtime
                .agent_registry
                .agent_routes
                .contains_key(&id)
        );
        let now = path_std_time::Instant::now();
        let grace = h
            .config
            .accepted_harness_settings
            .agent_idle_unload()
            .expect("enabled");
        h.maintain_idle_delegates(now);
        h.maintain_idle_delegates(now + grace);
        drive_harness_until_history_complete(&mut h);
        h.maintain_idle_delegates(now + grace + Duration::from_secs(1));
        assert!(
            h.agent_runtime.agent_registry.roster_loaded.contains(&id),
            "restart={restart}"
        );
        h.shutdown().expect("shutdown");
    }
}

#[test]
fn delegate_retry_is_unsettled_and_busy() {
    let td = TempDir::new().expect("tempdir");
    let mut h = echo_harness(td.path()).expect("start");
    let frames = connect_operator(&mut h);
    connect_ready_configured_extension(
        &mut h,
        "retry-provider",
        "retry-provider",
        tau_proto::ClientKind::Provider,
    );
    h.provider_runtime.model_routes.insert(
        "test/model".into(),
        crate::test_connection_id("retry-provider"),
    );
    let (id, prompt) = timed_delegate(&mut h);
    let source = h.provider_runtime.pending_prompts[&prompt].clone();
    h.handle_extension_event_inner(
        &source,
        Event::ProviderAttemptFailedReported(tau_proto::ProviderAttemptFailedReport {
            incomplete_thinking: false,
            dispatch_to_first_semantic_us: None,
            agent_prompt_id: prompt,
            agent_id: id.clone(),
            category: tau_proto::ProviderRetryCategory::Transport,
            retry_after_millis: Some(60000),
            error: Some("connection lost".to_owned()),
            usage: None,
            backend: None,
            provider_response_id: None,
            ws_pool_delta: None,
        }),
    )
    .expect("failure");
    let tree = h
        .session_runtime
        .agent_store
        .agent(id.as_str())
        .expect("tree");
    assert!(tree.pending_inference_retry().is_some());
    let history = h
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(id.as_str())
        .expect("journal");
    assert!(!Harness::settled_worker_history(tree, history.iter()));
    let unload = request(id.clone());
    request_unload(&mut h, &unload);
    assert_eq!(
        directed_outcome(&frames, &unload),
        Some(tau_proto::UnloadSessionAgentOutcome::AgentBusy)
    );
    h.shutdown().expect("shutdown");
    drop(h);
    let mut h =
        echo_harness_with_start_reason("s1", td.path(), tau_proto::SessionStartReason::Resume)
            .expect("resume");
    let frames = connect_operator(&mut h);
    request_unload(&mut h, &unload);
    assert_eq!(
        directed_outcome(&frames, &unload),
        Some(tau_proto::UnloadSessionAgentOutcome::AgentBusy)
    );
    h.shutdown().expect("shutdown");
}

#[test]
fn delegate_completed_then_compacted_remains_loadable() {
    let td = TempDir::new().expect("tempdir");
    let mut h = echo_harness(td.path()).expect("start");
    let frames = connect_operator(&mut h);
    let id = completed_delegate(&mut h);
    let before = h
        .session_runtime
        .agent_store
        .agent(id.as_str())
        .expect("tree")
        .head()
        .expect("completed head");
    enable_remote_compaction_for_test_model(&mut h);
    h.provider_runtime
        .model_info
        .get_mut(&"test/model".into())
        .expect("test model")
        .supports_standalone_compaction = true;
    h.handle_client_event_inner(
        &crate::test_connection_id("operator"),
        Event::UiCompactRequest(tau_proto::UiCompactRequest {
            session_id: test_session_id("s1"),
            target_agent_id: Some(id.clone()),
        }),
    )
    .expect("UI compact");
    let compact = read_nth_prompt_created(&h, 1);
    h.handle_provider_response_finished(standalone_compaction_success_response(
        &compact, "summary",
    ))
    .expect("compact");
    let tree = h
        .session_runtime
        .agent_store
        .agent(id.as_str())
        .expect("tree");
    let after = tree.head().expect("compacted head");
    assert_ne!(before, after);
    assert!(tree.is_ancestor_head(
        tau_proto::AgentHead::Node(before),
        tau_proto::AgentHead::Node(after)
    ));
    let unload = request(id.clone());
    request_unload(&mut h, &unload);
    assert_eq!(
        directed_outcome(&frames, &unload),
        Some(tau_proto::UnloadSessionAgentOutcome::Unloaded)
    );
    request_load(&mut h, &id, "load");
    drive_storage_until(&mut h, |_| load_result(&frames, "load").is_some());
    assert_eq!(load_result(&frames, "load"), Some(Loaded::Loaded));
    h.shutdown().expect("shutdown");
}
