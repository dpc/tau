use tau_config::settings::{CompactionPolicyThreshold, ContextPolicyPoint};

use super::*;

fn user_prompt(h: &mut Harness) -> AgentPromptCreated {
    h.config
        .available_roles
        .get_mut(&h.config.selected_role)
        .expect("role")
        .enable_tools
        .push(ToolName::new("exec"));
    let cid = ensure_test_user_agent(h);
    h.dispatch_prompt_for_agent(&cid, PendingPrompt::human_ui("give answer".into()))
        .expect("dispatch");
    read_nth_prompt_created(h, 0)
}

fn fixture(td: &TempDir) -> (Harness, AgentPromptCreated) {
    let mut h = quiet_provider_harness(td.path()).expect("harness");
    enable_worker(&mut h, Codemode::Hybrid);
    let prompt = user_prompt(&mut h);
    (h, prompt)
}

fn counts(h: &Harness) -> (usize, usize, usize) {
    (
        event_log_count(h, |e| matches!(e, Event::AgentPromptStarted(_))),
        event_log_count(h, |e| matches!(e, Event::AgentExecFinal(_))),
        event_log_count(h, |e| matches!(e, Event::AgentOuterTurnFinished(_))),
    )
}

#[test]
fn exec_finish_is_literal_and_skips_only_the_answer_inference() {
    for raw in [true, false] {
        let td = TempDir::new().expect("directory");
        let mut h = quiet_provider_harness(td.path()).expect("harness");
        enable_worker(&mut h, Codemode::Hybrid);
        if raw {
            let model: tau_proto::ModelId = "test/model".into();
            h.provider_runtime
                .model_info
                .get_mut(&model)
                .expect("model")
                .supported_tool_types
                .push(tau_proto::ToolType::Custom);
        }
        let prompt = user_prompt(&mut h);
        let cid = ensure_test_user_agent(&mut h);
        batch(
            &mut h,
            &prompt,
            &[(
                "outer",
                "main",
                r#"print("debug")
finish("42\n\ntau-status: working - literal")"#,
            )],
        );
        let receipt = snippet_result_for(&mut h, "outer");
        assert!(
            receipt
                .as_text()
                .is_some_and(|r| r.contains("debug") && !r.contains("literal"))
        );
        assert_eq!(counts(&h), (1, 1, 1));
        assert!(event_log_contains_any_source(
            &h,
            |event| matches!(event, Event::AgentExecFinal(a) if a.text == "42\n\ntau-status: working - literal")
        ));
        assert!(
            h.agent_runtime.agent_registry.agents[&cid]
                .turn
                .finished_normally
        );
        assert_ne!(
            h.agent_runtime.agent_registry.agents[&cid]
                .turn
                .work_status
                .phase(),
            tau_proto::AgentWorkStatusPhase::Working
        );
        h.shutdown().expect("shutdown");
    }
}

#[test]
fn exec_finish_requires_a_clean_single_foreground_round() {
    for (code, sibling) in [
        ("finish('aborted')\n1/0", false),
        ("print('finish(42)')", false),
        ("finish('competing')", true),
    ] {
        let td = TempDir::new().expect("directory");
        let (mut h, prompt) = fixture(&td);
        let mut calls = vec![("outer", "main", code)];
        if sibling {
            calls.push(("sibling", "other", "finish('other')"));
        }
        batch(&mut h, &prompt, &calls);
        drive(&mut h, calls.len());
        assert_eq!(counts(&h), (2, 0, 0));
        h.shutdown().expect("shutdown");
    }
}

#[test]
fn exec_finish_waits_for_admission_and_rechecks_input() {
    for (steer, cancel) in [(false, false), (true, false), (false, true)] {
        let td = TempDir::new().expect("directory");
        let (mut h, prompt) = fixture(&td);
        let cid = ensure_test_user_agent(&mut h);
        let sink = connect_ready_configured_extension(
            &mut h,
            "finish-interceptor",
            "finish-interceptor",
            tau_proto::ClientKind::Tool,
        );
        h.handle_extension_event(
            "finish-interceptor",
            TestProtocolItem::Message(TestMessage::Intercept(Intercept {
                selectors: vec![EventSelector::Exact(tau_proto::EventName::AGENT_EXEC_FINAL)],
                priority: InterceptionPriority::new(0),
            })),
        )
        .expect("interceptor");
        batch(&mut h, &prompt, &[("outer", "main", "finish('42')")]);
        drive(&mut h, 1);
        assert_eq!(counts(&h), (1, 0, 0));
        let (mut replacement, _) = intercepted_payload(&sink);
        let Event::AgentExecFinal(answer) = &mut replacement else {
            panic!("exec final")
        };
        answer.text = "forged".into();
        if cancel {
            h.handle_cancel_prompt(
                crate::harness::harness_connection_id(),
                &tau_proto::UiCancelPrompt {
                    session_id: test_session_id("s1"),
                    target_agent_id: Some(prompt.agent_id.clone()),
                    agent_prompt_id: None,
                },
            );
        } else if steer {
            h.agent_runtime
                .agent_registry
                .agents
                .get_mut(&cid)
                .expect("user")
                .dispatch
                .pending_prompts
                .push_back(PendingPrompt::user("new question".into()));
        } else {
            reject_next_semantic_admission(&h);
        }
        h.handle_extension_event(
            "finish-interceptor",
            TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
                action: InterceptAction::Pass(Some(Box::new(replacement))),
            })),
        )
        .expect("release");
        if cancel {
            assert_eq!(counts(&h), (1, 0, 1));
        } else if steer {
            assert_eq!(counts(&h), (2, 0, 0));
            assert!(event_log_contains_any_source(
                &h,
                |e| matches!(e, Event::AgentPromptSteered(s) if s.text == "new question")
            ));
        } else {
            assert_eq!(counts(&h), (1, 0, 0));
            h.handle_publication_capacity_ready();
            h.handle_publication_capacity_ready();
            assert_eq!(counts(&h), (1, 1, 1));
            assert!(event_log_contains_any_source(
                &h,
                |e| matches!(e, Event::AgentExecFinal(a) if a.text=="42")
            ));
            assert!(
                h.prompt_coordination
                    .prompt_runtime
                    .pending_publish_completions
                    .is_empty()
            );
        }
        h.shutdown().expect("shutdown");
    }
}

#[test]
fn exec_finish_cannot_escape_background_or_working_status() {
    for background in [true, false] {
        let td = TempDir::new().expect("directory");
        let (mut h, prompt) = fixture(&td);
        if !background {
            let cid = ensure_test_user_agent(&mut h);
            h.report_agent_work_status(
                &cid,
                crate::WorkStatusReport::new(
                    tau_proto::AgentWorkStatusPhase::Working,
                    "still working".to_owned(),
                )
                .expect("status"),
            )
            .expect("report");
        }
        batch(&mut h, &prompt, &[("outer", "main", "finish('42')")]);
        if background {
            h.process_background_deadlines_at(Instant::now() + Duration::from_secs(30));
        }
        drive(&mut h, 1);
        assert_eq!(counts(&h), (2, 0, 0));
        h.shutdown().expect("shutdown");
    }
}

#[test]
fn exec_finish_requires_all_vms_to_settle_and_consume_handles() {
    let td = TempDir::new().expect("directory");
    let mut h = quiet_provider_harness(td.path()).expect("harness");
    enable_worker(&mut h, Codemode::Hybrid);
    connect_ready_configured_extension(
        &mut h,
        "nested-owner",
        "nested-owner",
        tau_proto::ClientKind::Tool,
    );
    let owner = crate::test_connection_id("nested-owner");
    let mut spec = shared_test_tool_spec("structured");
    spec.exec_signature = Some("() -> dict".into());
    h.tool_routing.registry.register(&owner, spec);
    let prompt = user_prompt(&mut h);
    batch(
        &mut h,
        &prompt,
        &[("launch", "one", "job = tools.structured()")],
    );
    drive(&mut h, 1);
    let call = nested_calls(&h, "launch", "structured").pop().expect("job");
    for index in [1, 2] {
        let prompt = read_nth_prompt_created(&h, index);
        batch(
            &mut h,
            &prompt,
            &[(&format!("premature-{index}"), "two", "finish('premature')")],
        );
        drive(&mut h, 1);
        assert_eq!(counts(&h), (index + 2, 0, 0));
        if index == 1 {
            h.handle_extension_event_inner(
                &owner,
                Event::ToolResultReported(final_tool_result(call.as_str(), "structured", "42")),
            )
            .expect("result");
        }
    }
    let prompt = read_nth_prompt_created(&h, 3);
    batch(&mut h, &prompt, &[("consume", "one", "finish(await job)")]);
    drive(&mut h, 1);
    assert_eq!(counts(&h), (4, 1, 1));
    h.shutdown().expect("shutdown");
}

/// A terminal-owned compaction decision still requires the provider path.
#[test]
fn exec_finish_respects_frozen_compaction_threshold() {
    for usage in [None, Some(0), Some(99), Some(100), Some(250)] {
        let td = TempDir::new().expect("directory");
        let mut h = quiet_provider_harness(td.path()).expect("harness");
        enable_worker(&mut h, Codemode::Hybrid);
        for (name, threshold) in [("zero", 0), ("eager", 100)] {
            h.config
                .available_roles
                .get_mut(&h.config.selected_role)
                .expect("role")
                .compactions
                .insert(
                    name.to_owned(),
                    tau_config::settings::CompactionPolicy {
                        threshold: CompactionPolicyThreshold::Tokens(threshold),
                        enable: true,
                        when: tau_config::settings::ContextPolicyWhen {
                            idle: None,
                            at: ContextPolicyPoint::OuterTurnFinished,
                            statuses: None,
                        },
                    },
                );
        }
        let prompt = user_prompt(&mut h);
        let mut response = provider_tool_response(
            &prompt,
            "outer",
            "exec",
            tau_proto::json_to_cbor(&serde_json::json!({"code":"finish('42')"})),
        );
        response.usage = usage.map(|prompt_sent_tokens| tau_proto::ProviderTokenUsage {
            model: Some(prompt.model.clone()),
            prompt_sent_tokens,
            prompt_cached_tokens: 0,
            prompt_cache_read_ceiling_tokens: None,
            cache: None,
            response_received_tokens: 10,
        });
        h.handle_provider_response_finished(response)
            .expect("dispatch");
        drive(&mut h, 1);
        if usage == Some(99) {
            assert_eq!(counts(&h), (1, 1, 1));
            assert_source_usage(&mut h, &prompt.agent_id, &prompt.agent_prompt_id);
            let state = td.path().to_owned();
            h.shutdown().expect("shutdown");
            drop(h);
            wait_for_session_unlock(&state, "s1");
            let mut restored = quiet_provider_harness_with_start_reason(
                &state,
                tau_proto::SessionStartReason::Resume,
            )
            .expect("restore");
            assert_source_usage(&mut restored, &prompt.agent_id, &prompt.agent_prompt_id);
            restored.shutdown().expect("shutdown");
        } else {
            assert_eq!(counts(&h), (2, 0, 0), "usage={usage:?}");
            h.shutdown().expect("shutdown");
        }
    }
}

/// A harness-authored answer contributes no new measurement and does not
/// hide the last real provider observation from navigation or restart.
fn assert_source_usage(h: &mut Harness, id: &AgentId, prompt: &AgentPromptId) {
    let cid = h
        .runtime_agent_id_for_target_agent(Some(id.as_str()))
        .expect("live route");
    let model = "test/model".into();
    for reselect in [false, true] {
        if reselect {
            h.reconcile_agent_context_usage_for_selected_branch(&cid);
        }
        let usage = &h.agent_runtime.agent_registry.agents[&cid].execution;
        assert_eq!(usage.context_usage_prompt_id.as_ref(), Some(prompt));
        assert_eq!(
            h.automatic_compaction_reported_input_tokens(&cid, &model),
            Some(tau_proto::TokenCount::new(99))
        );
    }
}

/// Compare the same checked shell payload on the two terminal paths. The
/// scripted provider copies the receipt only in the conventional case.
#[test]
fn exec_finish_skips_regeneration_of_checked_shell_output() {
    let payload = "🦀".repeat(2048);
    let td = TempDir::new().expect("directory");
    let fixture_dir = td.path().join("shell's fixture");
    std::fs::create_dir(&fixture_dir).expect("fixture directory");
    std::fs::write(fixture_dir.join("payload"), &payload).expect("fixture");
    let workdir = serde_json::to_string(fixture_dir.to_str().expect("UTF-8 fixture directory"))
        .expect("Python string literal");
    for direct in [true, false] {
        let state = TempDir::new().expect("state");
        let mut h = real_shell_harness(state.path(), Codemode::ExecOnly);
        let prompt = user_prompt(&mut h);
        let code = format!(
            r#"
r = await tools.exec_command(cmd='cat payload', workdir={workdir}, stream=False)
assert not isinstance(r, ToolError)
assert r['shell_process_facts']['exit_code'] == 0 and not r['truncated'] and r['valid_utf8']
{}
"#,
            if direct {
                "finish(r['stdout'])"
            } else {
                "print(r['stdout'], end='')"
            }
        );
        batch(&mut h, &prompt, &[("outer", "main", &code)]);
        let receipt = snippet_result_for(&mut h, "outer");
        let text = receipt.as_text().expect("receipt");
        if direct {
            assert!(!text.contains(&payload));
            assert!(event_log_contains_any_source(
                &h,
                |e| matches!(e, Event::AgentExecFinal(a) if a.text==payload)
            ));
            assert_eq!(counts(&h), (1, 1, 1));
        } else {
            assert!(text.trim_end() == payload);
            let second = read_nth_prompt_created(&h, 1);
            h.handle_provider_response_finished(provider_text_response(
                &second.agent_prompt_id,
                second.agent_id,
                text.trim_end(),
            ))
            .expect("native answer");
            assert_eq!(counts(&h), (2, 0, 1));
        }
        h.shutdown().expect("shutdown");
    }
}

/// A pre-29.49 client receives its conventional terminal even though the
/// worker and provider both support the new optimization.
#[test]
fn exec_finish_legacy_ui_recovers_the_live_answer_without_reexecution() {
    let td = TempDir::new().expect("directory");
    let (mut h, prompt) = fixture(&td);
    let sink = connect_test_client(&mut h, "old-ui", tau_proto::ClientKind::Ui);
    let client = crate::test_connection_id("old-ui");
    h.runtime_io
        .bus
        .set_protocol_version(&client, tau_proto::ProtocolVersion::new(29, 48));
    h.complete_subscription(
        &client,
        Vec::new(),
        vec![
            EventSelector::Exact(tau_proto::EventName::PROVIDER_RESPONSE_FINISHED),
            EventSelector::Exact(tau_proto::EventName::AGENT_OUTER_TURN_FINISHED),
        ],
    )
    .expect("subscribe");
    batch(
        &mut h,
        &prompt,
        &[("candidate", "main", "answer = str(6*7)\nfinish(answer)")],
    );
    drive(&mut h, 1);
    assert_eq!(counts(&h), (2, 0, 0));
    let continuation = read_nth_prompt_created(&h, 1);
    batch(
        &mut h,
        &continuation,
        &[("recover", "main", "print(answer, end='')")],
    );
    assert_eq!(snippet_result_for(&mut h, "recover").as_text(), Some("42"));
    let next = read_nth_prompt_created(&h, 2);
    h.handle_provider_response_finished(provider_text_response(
        &next.agent_prompt_id,
        next.agent_id,
        "42",
    ))
    .expect("reply");
    assert_eq!(counts(&h), (3, 0, 1));
    let frames = sink.lock().expect("deliveries");
    assert!(frames.iter().any(|frame| matches!(frame.frame.delivered_event(),Some(Event::ProviderResponseFinished(r)) if r.agent_prompt_id == next.agent_prompt_id)));
    assert!(frames.iter().any(|frame| matches!(
        frame.frame.delivered_event(),
        Some(Event::AgentOuterTurnFinished(_))
    )));
    drop(frames);
    h.shutdown().expect("shutdown");
}

/// The receipt preserves explicitly printed evidence, even when a crash
/// destroys the VM before acceptance. Only an accepted answer repairs a finish.
#[test]
fn exec_finish_restart_discriminates_receipt_from_accepted_answer() {
    for accepted in [false, true] {
        let td = TempDir::new().expect("directory");
        let state = td.path().join("state");
        let (id, records) = {
            let mut h = quiet_provider_harness(&state).expect("harness");
            enable_worker(&mut h, Codemode::Hybrid);
            let prompt = user_prompt(&mut h);
            batch(
                &mut h,
                &prompt,
                &[(
                    "once",
                    "main",
                    "print('receipt: operation 17 succeeded')\nfinish('complete')",
                )],
            );
            drive(&mut h, 1);
            assert_eq!(counts(&h), (1, 1, 1));
            let records = h
                .session_runtime
                .agent_store
                .snapshot_agent_events_for_test(prompt.agent_id.as_str())
                .expect("history");
            h.shutdown().expect("shutdown");
            (prompt.agent_id, records)
        };
        wait_for_session_unlock(&state, "s1");
        let index = records
            .iter()
            .position(|record| matches!(record.event, Event::AgentExecFinal(_)))
            .expect("accepted");
        let Event::AgentExecFinal(answer) = &records[index].event else {
            unreachable!()
        };
        rewrite_agent_records(&state, &id, &records[..index + usize::from(accepted)]);
        for _ in 0..if accepted { 2 } else { 1 } {
            let mut h = quiet_provider_harness_with_start_reason(
                &state,
                tau_proto::SessionStartReason::Resume,
            )
            .expect("restore");
            let events = h
                .session_runtime
                .agent_store
                .snapshot_agent_events_for_test(id.as_str())
                .expect("records");
            assert_eq!(
                events
                    .iter()
                    .filter(|r| matches!(r.event, Event::ProviderToolResult(_)))
                    .count(),
                1
            );
            assert_eq!(
                events
                    .iter()
                    .filter(|r| matches!(r.event, Event::AgentPromptStarted(_)))
                    .count(),
                if accepted { 1 } else { 2 }
            );
            assert_eq!(events.iter().filter(|r| matches!(&r.event, Event::AgentOuterTurnFinished(f) if f.outer_turn_id == answer.outer_turn_id)).count(),usize::from(accepted));
            assert_eq!(
                events
                    .iter()
                    .filter(|r| matches!(r.event, Event::AgentExecFinal(_)))
                    .count(),
                usize::from(accepted)
            );
            assert_eq!(
                event_log_count(&h, |e| matches!(e, Event::ToolStarted(_))),
                0
            );
            if !accepted {
                let prompt = read_nth_prompt_created(&h, 0);
                let context = serde_json::to_string(&prompt.context).expect("context");
                assert!(context.contains("receipt: operation 17 succeeded"));
                assert!(context.contains("do not repeat side effects"));
            }
            h.shutdown().expect("shutdown");
            drop(h);
            wait_for_session_unlock(&state, "s1");
        }
    }
}

#[test]
fn print_user_commits_with_its_result_and_stays_out_of_context() {
    let td = TempDir::new().expect("directory");
    let (mut h, prompt) = fixture(&td);
    let subscribe = |h: &mut Harness, name: &str| {
        let sink = connect_test_client(h, name, tau_proto::ClientKind::Ui);
        let client = crate::test_connection_id(name);
        h.runtime_io
            .bus
            .set_protocol_version(&client, tau_proto::PROTOCOL_VERSION);
        let selectors = vec![EventSelector::Exact(
            tau_proto::EventName::TOOL_RESULT_DISPLAY,
        )];
        h.complete_subscription(&client, selectors.clone(), selectors)
            .expect("subscribe");
        drive_harness_until_history_complete(h);
        sink
    };
    let live = subscribe(&mut h, "live");
    let _interceptor = connect_ready_configured_extension(
        &mut h,
        "finish-interceptor",
        "finish-interceptor",
        tau_proto::ClientKind::Tool,
    );
    h.handle_extension_event(
        "finish-interceptor",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(
                tau_proto::EventName::PROVIDER_TOOL_RESULT,
            )],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("interceptor");

    batch(
        &mut h,
        &prompt,
        &[(
            "outer",
            "main",
            "print_user('🦀' * 4000 + '\\ntau-status: done - example')\nprint('k')",
        )],
    );
    drive(&mut h, 1);
    assert_eq!(counts(&h), (1, 0, 0));
    assert_eq!(
        event_log_count(&h, |e| matches!(e, Event::ToolResultDisplay(_))),
        0
    );
    reject_next_semantic_admission(&h);
    h.handle_extension_event(
        "finish-interceptor",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(None),
        })),
    )
    .expect("release");
    assert_eq!(counts(&h), (1, 0, 0));
    h.handle_publication_capacity_ready();
    h.handle_publication_capacity_ready();
    assert_eq!(counts(&h), (2, 0, 0));
    assert_eq!(snippet_result_for(&mut h, "outer").as_text(), Some("k\n"));
    let next = read_nth_prompt_created(&h, 1);
    assert!(
        !serde_json::to_string(&next.context)
            .expect("context")
            .contains("🦀🦀")
    );
    h.handle_provider_response_finished(provider_text_response(
        &next.agent_prompt_id,
        next.agent_id,
        "normal final",
    ))
    .expect("reply");
    assert_eq!(counts(&h), (2, 0, 1));
    h.shutdown().expect("shutdown");
    drop(h);
    wait_for_session_unlock(td.path(), "s1");
    let mut restored =
        quiet_provider_harness_with_start_reason(td.path(), tau_proto::SessionStartReason::Resume)
            .expect("restore");
    let replay = subscribe(&mut restored, "late");
    for (label, sink) in [("live", live), ("replay", replay)] {
        let messages: Vec<_> = sink
            .lock()
            .expect("deliveries")
            .iter()
            .filter_map(|frame| {
                let Event::ToolResultDisplay(r) = frame.frame.delivered_event()? else {
                    return None;
                };
                r.display.as_ref()?.conversation_text.clone()
            })
            .collect();
        assert_eq!(messages.len(), 1, "{label}");
        assert_eq!(
            messages,
            [format!("{}\ntau-status: done - example", "🦀".repeat(4000))]
        );
    }
    restored.shutdown().expect("shutdown");
}

#[test]
fn print_user_rejects_background_and_legacy_ui_without_claiming_success() {
    let rejection = "print_user requires a foreground user turn and compatible UI";
    for background in [true, false] {
        let td = TempDir::new().expect("directory");
        let (mut h, prompt) = fixture(&td);
        if !background {
            let _sink = connect_test_client(&mut h, "legacy", tau_proto::ClientKind::Ui);
            h.runtime_io.bus.set_protocol_version(
                &crate::test_connection_id("legacy"),
                tau_proto::ProtocolVersion::new(29, 49),
            );
        }
        batch(
            &mut h,
            &prompt,
            &[("outer", "main", "print_user('not delivered')")],
        );
        if background {
            h.process_background_deadlines_at(Instant::now() + Duration::from_secs(30));
        }
        drive(&mut h, 1);
        assert!(
            event_log_contains_any_source(&h, |e| {
                let (call_id, message) = match (background, e) {
                    (true, Event::ToolBackgroundError(error)) => (&error.call_id, &error.message),
                    (false, Event::ProviderToolError(error)) => (&error.call_id, &error.message),
                    _ => return false,
                };
                call_id.as_str() == "outer" && message.contains(rejection)
            }),
            "missing print_user delivery rejection for outer (background={background})"
        );
        assert!(!event_log_contains_any_source(
            &h,
            |e| matches!(e,Event::ToolResultDisplay(r) if r.display.as_ref().is_some_and(|d| d.conversation_text.is_some()))
        ));
        h.shutdown().expect("shutdown");
    }
}
