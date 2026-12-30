//! Tests for status reporting behavior.

use tau_config::settings::AgentWatchRetryNotificationPolicy;
use tau_proto::ProviderStopReason;

use super::*;
use crate::harness::{WORKING_FINAL_STATUS_REMINDER, assistant_text_from_output_items};

/// The originating role controls attention independently of status. Only
/// committed requests reach live subscribers; the provider gets no schema.
#[test]
fn request_attention_follows_role_and_committed_trailer_block() {
    let attention = "tau-request-attention: Approve the \"λ\" release?";
    let status = "tau-status: done - Ready";
    for (enabled, lines, visible) in [
        (true, vec![attention], "Ready.".to_owned()),
        (true, vec![attention, status], "Ready.".to_owned()),
        (true, vec![status, attention], "Ready.".to_owned()),
        (
            false,
            vec![attention, status],
            format!("Ready.\n{attention}"),
        ),
        (
            false,
            vec![status, attention],
            format!("Ready.\n{attention}"),
        ),
        (
            false,
            vec![status, attention, status],
            format!("Ready.\n{attention}"),
        ),
    ] {
        let td = TempDir::new().expect("tempdir");
        let mut h = quiet_provider_harness(td.path()).expect("start");
        h.install_internal_tool_handlers(vec![path_std_sync::Arc::new(RejectingStatusTool)]);
        let cid = ensure_test_user_agent(&mut h);
        if enabled {
            let role = h.role_name_for_agent_id(&cid);
            h.config
                .available_roles
                .get_mut(&role)
                .expect("configured role")
                .enable_tools
                .push(ToolName::new("request_attention"));
        }
        let mut subscribe = |name, version| {
            let frames = connect_test_tool(&mut h, name);
            let connection = crate::test_connection_id(name);
            h.runtime_io.bus.set_protocol_version(&connection, version);
            h.complete_subscription(
                &connection,
                vec![],
                vec![EventSelector::Exact(
                    tau_proto::EventName::AGENT_ATTENTION_REQUESTED,
                )],
            )
            .expect("subscribe");
            frames
        };
        let live = subscribe("attention-observer", tau_proto::PROTOCOL_VERSION);
        let old = subscribe("older-observer", tau_proto::ProtocolVersion::new(29, 1));
        h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("finish".into()))
            .expect("dispatch prompt");
        let prompt = read_nth_prompt_created(&h, 0);
        assert!(
            !prompt
                .tools
                .iter()
                .any(|tool| tool.name.as_str() == "request_attention")
        );
        let raw = format!("Ready.\n{}", lines.join("\n"));
        let response =
            provider_text_response(&prompt.agent_prompt_id, prompt.agent_id.clone(), &raw);
        h.handle_provider_response_finished(response.clone())
            .expect("commit response");
        h.handle_provider_response_finished(response)
            .expect("ignore repeated terminal");
        let frames = live.lock().expect("live captured frames");
        let requests = frames
            .iter()
            .filter_map(|routed| match peel_inner_event(&routed.frame) {
                Some(Event::AgentAttentionRequested(request)) => Some(request),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(requests.len(), usize::from(enabled));
        assert!(
            !old.lock()
                .expect("older peer frames")
                .iter()
                .any(|frame| matches!(
                    peel_inner_event(&frame.frame),
                    Some(Event::AgentAttentionRequested(_))
                ))
        );
        if let Some(request) = requests.first() {
            assert_eq!(request.session_id, h.session_runtime.current_session_id);
            assert_eq!(request.agent_id, prompt.agent_id);
            assert_eq!(request.reason, "Approve the \"λ\" release?");
        }
        let body = event_log_events(&h)
            .into_iter()
            .find_map(|event| match event {
                Event::ProviderResponseFinished(r)
                    if r.agent_prompt_id == prompt.agent_prompt_id =>
                {
                    assistant_text_from_output_items(&r.output_items)
                }
                _ => None,
            });
        assert_eq!(body.as_deref(), Some(visible.as_str()));
        drop(frames);
        // SPEC-provider-history-continuity: disjoint accepted runs and
        // unauthorized controls still reconstruct the same typed message.
        h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("continue".into()))
            .expect("continue");
        assert!(read_nth_prompt_created(&h, 1).context.flatten_iter().any(|item|
            matches!(item, ContextItem::Message(message) if message.role == tau_proto::ContextRole::Assistant && matches!(&message.content[..], [ContentPart::Text { text }] if text == &raw))));
        h.shutdown().expect("shutdown");
    }
}

/// Hidden controls are callable only by an agent with the corresponding role
/// permission. A peer cannot borrow the agent's enabled route.
#[test]
fn hidden_response_controls_obey_role_and_caller() {
    for enabled in [false, true] {
        let td = TempDir::new().expect("tempdir");
        let mut h = quiet_provider_harness(td.path()).expect("harness");
        h.install_internal_tool_handlers(vec![path_std_sync::Arc::new(RejectingStatusTool)]);
        let cid = ensure_test_user_agent(&mut h);
        let agent_id = durable_agent_id_for_conversation(&h, &cid);
        let role = h.role_name_for_agent_id(&cid);
        let role = h.config.available_roles.get_mut(&role).expect("role");
        if enabled {
            role.enable_tools.push(ToolName::new("request_attention"));
        } else {
            role.disable_tools.push(ToolName::new("status"));
        }
        let live = connect_test_tool(&mut h, "attention-call-observer");
        let observer = crate::test_connection_id("attention-call-observer");
        h.runtime_io
            .bus
            .set_protocol_version(&observer, tau_proto::PROTOCOL_VERSION);
        h.complete_subscription(
            &observer,
            vec![],
            vec![EventSelector::Exact(
                tau_proto::EventName::AGENT_ATTENTION_REQUESTED,
            )],
        )
        .expect("subscribe to attention");
        connect_ready_configured_extension(
            &mut h,
            "peer-caller",
            "peer-caller",
            tau_proto::ClientKind::Tool,
        );
        let args = |pairs: &[(&str, &str)]| {
            CborValue::Map(
                pairs
                    .iter()
                    .map(|(key, value)| {
                        (
                            CborValue::Text((*key).into()),
                            CborValue::Text((*value).into()),
                        )
                    })
                    .collect(),
            )
        };
        let status_args = args(&[("state", "done"), ("description", "Complete")]);
        let attention_args = args(&[("reason", "Please approve the change.")]);
        for (name, arguments) in [
            ("status", &status_args),
            ("request_attention", &attention_args),
        ] {
            h.handle_extension_event(
                "peer-caller",
                TestProtocolItem::Message(TestMessage::Emit(tau_proto::Emit {
                    event: Box::new(Event::ToolRequest(tau_proto::ToolRequest {
                        call_id: format!("peer-{name}").into(),
                        tool_name: ToolName::new(name),
                        tool_type: tau_proto::ToolType::Function,
                        arguments: arguments.clone(),
                        agent_id: agent_id.clone(),
                        originator: tau_proto::PromptOriginator::User,
                    })),
                    persist: false,
                })),
            )
            .expect("reject spoofed ownership");
        }
        assert_eq!(
            h.agent_runtime.agent_registry.agents[&cid]
                .turn
                .work_status
                .phase(),
            tau_proto::AgentWorkStatusPhase::Unreported
        );
        h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("call controls".into()))
            .expect("prompt");
        let prompt = read_nth_prompt_created(&h, 0);
        assert!(
            prompt
                .tools
                .iter()
                .all(|tool| !matches!(tool.name.as_str(), "status" | "request_attention"))
        );
        let mut response = provider_tool_response(&prompt, "agent-status", "status", status_args);
        response.output_items.extend(
            provider_tool_response(
                &prompt,
                "agent-attention",
                "request_attention",
                attention_args,
            )
            .output_items,
        );
        h.handle_provider_response_finished(response.clone())
            .expect("apply authorized calls");
        h.handle_provider_response_finished(response)
            .expect("ignore repeated terminal");
        assert_eq!(
            h.agent_runtime.agent_registry.agents[&cid]
                .turn
                .work_status
                .title(),
            enabled.then_some("Complete")
        );
        assert_eq!(
            event_log_count(&h, |event| matches!(event, Event::ToolStarted(started)
                if matches!(started.call_id.as_str(), "agent-status" | "agent-attention")
            )),
            if enabled { 2 } else { 0 },
        );
        assert_eq!(
            live.lock()
                .expect("live events")
                .iter()
                .filter(|frame| matches!(
                    peel_inner_event(&frame.frame), Some(Event::AgentAttentionRequested(r))
                        if r.agent_id == agent_id && r.reason == "Please approve the change."
                ))
                .count(),
            usize::from(enabled)
        );
        h.shutdown().expect("shutdown");
    }
}

/// A trailer closes a Working task without a status tool continuation; the
/// watcher gets the ordinary transition and only the actual response body.
#[test]
fn final_response_trailer_closes_work_and_projects_only_prose() {
    let td = TempDir::new().expect("tempdir");
    let sp = td.path().join("state");
    let mut h = echo_harness(&sp).expect("start");
    let recorder = path_std_sync::Arc::new(RecordingSelfInfoTool(path_std_sync::Mutex::new(None)));
    h.install_internal_tool_handlers(vec![
        path_std_sync::Arc::new(RejectingStatusTool),
        recorder.clone(),
    ]);
    let cid = ensure_test_user_agent(&mut h);
    let id = durable_agent_id_for_conversation(&h, &cid);
    let watcher = h.create_durable_user_agent(
        h.session_runtime.current_session_id.clone(),
        &h.config.selected_role.clone(),
    );
    let watcher_id = durable_agent_id_for_conversation(&h, &watcher);
    finish_test_agent_context_wait(&mut h, &watcher_id);
    h.set_agent_watch(
        watcher_id.as_str(),
        id.as_str(),
        true,
        tau_proto::AgentWatchUpdateCause::AgentWatchEnable,
    );
    for (index, body) in ["", "Finished."].into_iter().enumerate() {
        if index == 0 {
            h.report_agent_work_status(
                &cid,
                crate::WorkStatusReport::new(
                    tau_proto::AgentWorkStatusPhase::Working,
                    "Building".into(),
                )
                .expect("valid Working report"),
            )
            .expect("report Working");
        }
        h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("finish".into()))
            .expect("dispatch prompt");
        let mut prompt = match &h.agent_runtime.agent_registry.agents[&cid].turn.turn_state {
            AgentTurnState::AgentThinking { agent_prompt_id } => agent_prompt_id.clone(),
            state => panic!("no prompt: {state:?}"),
        };
        if index == 1 {
            let snapshot = event_log_events(&h)
                .into_iter()
                .find_map(|e| match e {
                    Event::AgentPromptCreated(created) if created.agent_prompt_id == prompt => {
                        Some(created)
                    }
                    _ => None,
                })
                .expect("dispatched prompt");
            let mut response = provider_tool_response(
                &snapshot,
                "check-first",
                "record_self_info",
                CborValue::Map(Vec::new()),
            );
            for (position, phase, text) in [
                (
                    0,
                    tau_proto::MessagePhase::Commentary,
                    "Checking.\n```sh\nmake\n```\ntau-status: working - Starting checks\n",
                ),
                (
                    2,
                    tau_proto::MessagePhase::PartialAnswer,
                    "In progress.\ntau-status: working - Running checks",
                ),
            ] {
                let mut msg = provider_text_response(&prompt, id.clone(), text)
                    .output_items
                    .remove(0);
                let ContextItem::Message(item) = &mut msg else {
                    panic!("message fixture")
                };
                item.phase = Some(phase);
                response.output_items.insert(position, msg);
            }
            response
                .output_items
                .extend(provider_text_response(&prompt, id.clone(), "Next.").output_items);
            h.handle_provider_response_finished(response.clone())
                .expect("dispatch tool continuation");
            h.handle_provider_response_finished(response)
                .expect("ignore duplicate");
            // This snapshot was taken inside the tool, before it settled.
            let observed = recorder.0.lock().expect("recorder");
            let status = &observed.as_ref().expect("tool ran").work_status;
            assert_eq!(status.phase(), tau_proto::AgentWorkStatusPhase::Working);
            assert_eq!(status.title(), Some("Running checks"));
            for label in ["Starting checks", "Running checks"] {
                assert_eq!(
                    session_agent_message_received_events(&h)
                        .iter()
                        .filter(
                            |msg| msg.kind == tau_proto::AgentMessageKind::WatchWorkStatus
                                && msg.sender_id == id
                                && msg
                                    .watch_work_status
                                    .as_ref()
                                    .and_then(|notice| notice.work_status.title())
                                    == Some(label)
                        )
                        .count(),
                    1
                );
            }
            let terminal = event_log_events(&h)
                .into_iter()
                .find_map(|e| match e {
                    Event::ProviderResponseFinished(r) if r.agent_prompt_id == prompt => Some(r),
                    _ => None,
                })
                .expect("committed intermediate response");
            assert_eq!(
                assistant_text_from_output_items(&terminal.output_items).as_deref(),
                Some("Checking.\n```sh\nmake\n```\nNext.")
            );
            assert!(
                matches!(&terminal.output_items[2], ContextItem::Message(item) if matches!(item.content.as_slice(), [ContentPart::Text { text }] if text == "In progress.\n"))
            );
            prompt = match &h.agent_runtime.agent_registry.agents[&cid].turn.turn_state {
                AgentTurnState::AgentThinking { agent_prompt_id } => agent_prompt_id.clone(),
                state => panic!("no continuation: {state:?}"),
            };
        }
        let text = format!("{body}\ntau-status: done - Build complete\n\n");
        let mut response = provider_text_response(&prompt, id.clone(), &text);
        if index == 0 {
            let mut partial = provider_text_response(&prompt, id.clone(), "Draft.\n")
                .output_items
                .remove(0);
            let ContextItem::Message(message) = &mut partial else {
                panic!("message fixture")
            };
            message.phase = Some(tau_proto::MessagePhase::PartialAnswer);
            response.output_items.insert(0, partial);
            for _ in 0..2 {
                response
                    .output_items
                    .extend(provider_text_response(&prompt, id.clone(), &text).output_items);
            }
        }
        h.handle_provider_response_finished(response.clone())
            .expect("accept final");
        h.handle_provider_response_finished(response)
            .expect("ignore duplicate");
        let agent = &h.agent_runtime.agent_registry.agents[&cid];
        assert!(matches!(agent.turn.turn_state, AgentTurnState::Idle));
        assert_eq!(
            agent.turn.work_status.phase(),
            tau_proto::AgentWorkStatusPhase::Done
        );
        assert_eq!(agent.turn.work_status.title(), Some("Build complete"));
        let finals: Vec<_> = event_log_events(&h)
            .into_iter()
            .filter_map(|e| match e {
                Event::ProviderResponseFinished(r) if r.agent_prompt_id == prompt => Some(r),
                _ => None,
            })
            .collect();
        assert_eq!(finals.len(), 1);
        assert_eq!(
            finals[0].final_status_disposition,
            tau_proto::FinalStatusDisposition::Accepted
        );
        assert!(
            !finals[0].output_items.is_empty(),
            "canonical empty message suppresses stdin stream fallback"
        );
        assert_eq!(
            assistant_text_from_output_items(&finals[0].output_items)
                .as_deref()
                .unwrap_or("")
                .trim_end(),
            body
        );
        let delivered: Vec<_> = session_agent_message_received_events(&h)
            .into_iter()
            .filter(|m| m.kind == tau_proto::AgentMessageKind::WatchResponse && m.sender_id == id)
            .map(|m| m.message.body().to_owned())
            .collect();
        assert_eq!(
            delivered,
            if body.is_empty() {
                vec![]
            } else {
                vec![body.to_owned()]
            }
        );
    }
    h.shutdown().expect("shutdown");
    drop(h);
    wait_for_session_unlock(&sp, "s1");
    let resumed = echo_harness_with_start_reason("s1", &sp, tau_proto::SessionStartReason::Resume)
        .expect("resume");
    assert!(resumed.agent_runtime.agent_watch.forward.is_empty());
    assert!(
        resumed
            .agent_runtime
            .agent_registry
            .agents
            .values()
            .all(|agent| agent.turn.work_status.phase()
                == tau_proto::AgentWorkStatusPhase::Unreported)
    );
}

/// An explicit continuation can report before its next sampling. Truncated
/// and unsuccessful responses keep their candidate as ordinary text.
#[test]
fn response_trailer_requires_success_but_not_end_turn() {
    for (reason, accepted) in [
        (ProviderStopReason::Continue, true),
        (ProviderStopReason::Length, false),
        (ProviderStopReason::Error, false),
    ] {
        let td = TempDir::new().expect("tempdir");
        let mut h = quiet_provider_harness(td.path()).expect("start");
        h.install_internal_tool_handlers(vec![path_std_sync::Arc::new(RejectingStatusTool)]);
        let cid = ensure_test_user_agent(&mut h);
        h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("check".into()))
            .expect("dispatch");
        let prompt = read_nth_prompt_created(&h, 0);
        let raw = "Checking.\ntau-status: working - Check continuation";
        let mut response = provider_text_response(&prompt.agent_prompt_id, prompt.agent_id, raw);
        response.stop_reason = reason;
        if reason == ProviderStopReason::Error {
            response.error = Some("provider failed".into());
        }
        h.handle_provider_response_finished(response)
            .expect("terminal");
        assert_eq!(
            h.agent_runtime.agent_registry.agents[&cid]
                .turn
                .work_status
                .title(),
            accepted.then_some("Check continuation")
        );
        let body = event_log_events(&h)
            .into_iter()
            .find_map(|event| match event {
                Event::ProviderResponseFinished(r)
                    if r.agent_prompt_id == prompt.agent_prompt_id =>
                {
                    assistant_text_from_output_items(&r.output_items)
                }
                _ => None,
            });
        assert_eq!(
            body.as_deref(),
            Some(if accepted { "Checking." } else { raw })
        );
        h.shutdown().expect("shutdown");
    }
}

/// A status-only commentary message is a valid report after another
/// commentary message, even when the first message has no trailing newline.
#[test]
fn standalone_status_in_following_commentary_message_is_applied() {
    let td = TempDir::new().expect("tempdir");
    let mut h = echo_harness(td.path().join("state")).expect("start");
    h.install_internal_tool_handlers(vec![std::sync::Arc::new(RejectingStatusTool)]);
    let cid = ensure_test_user_agent(&mut h);
    let id = durable_agent_id_for_conversation(&h, &cid);
    h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("publish".into()))
        .expect("dispatch prompt");
    let AgentTurnState::AgentThinking { agent_prompt_id } =
        &h.agent_runtime.agent_registry.agents[&cid].turn.turn_state
    else {
        panic!("expected dispatched prompt");
    };
    let prompt = agent_prompt_id.clone();
    let prose = "I'll publish the revision and verify it from the public seed.";
    let title = "Publishing the tested directory-serving revision.";
    let mut response = provider_text_response(&prompt, id.clone(), prose);
    response.output_items.extend(
        provider_text_response(&prompt, id, &format!("tau-status: waiting - {title}")).output_items,
    );
    for item in &mut response.output_items {
        let ContextItem::Message(message) = item else {
            panic!("expected message");
        };
        message.phase = Some(tau_proto::MessagePhase::Commentary);
    }
    h.handle_provider_response_finished(response)
        .expect("accept ordinary response");

    let status = &h.agent_runtime.agent_registry.agents[&cid].turn.work_status;
    assert_eq!(status.phase(), tau_proto::AgentWorkStatusPhase::Waiting);
    assert_eq!(status.title(), Some(title));
    let canonical = event_log_events(&h)
        .into_iter()
        .find_map(|event| match event {
            Event::ProviderResponseFinished(r) if r.agent_prompt_id == prompt => Some(r),
            _ => None,
        })
        .expect("canonical response");
    assert_eq!(
        assistant_text_from_output_items(&canonical.output_items).as_deref(),
        Some(prose)
    );
    h.shutdown().expect("shutdown");
}

/// Message boundaries do not close Markdown fences or combine fragments.
/// A complete directive must be standalone in the originating message.
#[test]
fn final_response_trailer_cannot_escape_its_text_or_tool_authority() {
    let td = TempDir::new().expect("tempdir");
    let mut h = echo_harness(td.path().join("state")).expect("start");
    h.install_internal_tool_handlers(vec![std::sync::Arc::new(RejectingStatusTool)]);
    let cid = ensure_test_user_agent(&mut h);
    let id = durable_agent_id_for_conversation(&h, &cid);
    let line = "tau-status: done - Example\u{2063}\u{1}";
    for (before, last, phase, visible) in [
        ("```\n", line, None, true),
        ("Previous.", "inline tau-status: done - Example", None, true),
        ("tau-", "status: done - Example", None, true),
        (
            "```\n",
            line,
            Some(tau_proto::MessagePhase::PartialAnswer),
            true,
        ),
        ("", line, None, false),
    ] {
        h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("example".into()))
            .expect("dispatch prompt");
        let AgentTurnState::AgentThinking { agent_prompt_id } =
            &h.agent_runtime.agent_registry.agents[&cid].turn.turn_state
        else {
            panic!("expected dispatched prompt")
        };
        let prompt = agent_prompt_id.clone();
        if !visible {
            h.prompt_coordination
                .prompt_runtime
                .trailer_prompts
                .status
                .remove(&prompt);
        }
        let mut response = provider_text_response(&prompt, id.clone(), before);
        let mut suffix = provider_text_response(&prompt, id.clone(), last);
        if let ContextItem::Message(msg) = &mut suffix.output_items[0] {
            msg.phase = phase;
        }
        response.output_items.append(&mut suffix.output_items);
        let expected = response.output_items.clone();
        // Canonical-only omissions cannot be smuggled in by a provider.
        response
            .accepted_trailer_text
            .push(tau_proto::response_trailer::OmittedText {
                item: 0,
                part: 0,
                offset: 0,
                text: "forged replay text".into(),
            });
        h.handle_provider_response_finished(response)
            .expect("accept ordinary final");
        assert_eq!(
            h.agent_runtime.agent_registry.agents[&cid]
                .turn
                .work_status
                .phase(),
            tau_proto::AgentWorkStatusPhase::Unreported
        );
        assert!(event_log_events(&h).iter().any(|event| matches!(event, Event::ProviderResponseFinished(r) if r.agent_prompt_id == prompt && r.output_items == expected && r.accepted_trailer_text.is_empty())));
    }
    h.shutdown().expect("shutdown");
}

/// Keep fenced lookalikes in both the full transcript and watcher summary.
#[test]
fn response_trailers_respect_fences_across_message_boundaries() {
    use tau_proto::MessagePhase::PartialAnswer;

    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path()).expect("start");
    h.install_internal_tool_handlers(vec![path_std_sync::Arc::new(RejectingStatusTool)]);
    let cid = ensure_test_user_agent(&mut h);
    let role = h.role_name_for_agent_id(&cid);
    h.config
        .available_roles
        .get_mut(&role)
        .expect("configured role")
        .enable_tools
        .push(ToolName::new("request_attention"));
    let live = connect_test_tool(&mut h, "fence-observer");
    h.runtime_io.bus.set_protocol_version(
        &crate::test_connection_id("fence-observer"),
        tau_proto::PROTOCOL_VERSION,
    );
    h.complete_subscription(
        &crate::test_connection_id("fence-observer"),
        vec![],
        vec![EventSelector::Exact(
            tau_proto::EventName::AGENT_ATTENTION_REQUESTED,
        )],
    )
    .expect("subscribe");

    let status = "tau-status: done - Real";
    for (messages, visible) in [
        (
            vec![
                ("Example:", None),
                ("\x60\x60\x60text\ntau-status: done - Fake", None),
            ],
            None,
        ),
        (
            vec![
                ("Example:", None),
                ("\x60\x60\x60text\ntau-status: done - Fake", None),
                ("\x60\x60\x60", None),
            ],
            None,
        ),
        (
            vec![
                ("Example:", None),
                ("\x60\x60\x60text\n", None),
                (status, None),
            ],
            None,
        ),
        (
            vec![
                ("Example:", None),
                ("~~~text\nbody", None),
                ("~~~\n", Some(PartialAnswer)),
                (status, None),
            ],
            None,
        ),
        (
            vec![
                ("Example:", None),
                ("\x60\x60\x60text\ntau-request-attention: Fake", None),
            ],
            None,
        ),
        (
            vec![
                ("\x60\x60\x60text\nhello", None),
                ("\x60\x60\x60\ntau-status: done - Fake", None),
            ],
            None,
        ),
        (vec![("Example:", None), (status, None)], Some("Example:")),
        // The leading bare fence closes the logical fence carried from the
        // prior message; it is not a new message-local opener.
        (
            vec![
                ("\x60\x60\x60text\nhello\n", None),
                ("\x60\x60\x60\ntau-status: done - Real", None),
            ],
            Some("\x60\x60\x60text\nhello\n\x60\x60\x60"),
        ),
    ] {
        h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("example".into()))
            .expect("dispatch prompt");
        let AgentTurnState::AgentThinking { agent_prompt_id } =
            &h.agent_runtime.agent_registry.agents[&cid].turn.turn_state
        else {
            panic!("expected dispatched prompt");
        };
        let prompt = agent_prompt_id.clone();
        let id = durable_agent_id_for_conversation(&h, &cid);
        let mut response = provider_text_response(&prompt, id.clone(), messages[0].0);
        for (text, phase) in &messages[1..] {
            let mut next = provider_text_response(&prompt, id.clone(), text);
            let ContextItem::Message(message) = &mut next.output_items[0] else {
                panic!("expected message");
            };
            message.phase = *phase;
            response.output_items.append(&mut next.output_items);
        }
        let original = response.output_items.clone();
        h.handle_provider_response_finished(response)
            .expect("commit response");
        let canonical = event_log_events(&h)
            .into_iter()
            .find_map(|event| match event {
                Event::ProviderResponseFinished(r) if r.agent_prompt_id == prompt => Some(r),
                _ => None,
            })
            .expect("canonical response");
        let work = &h.agent_runtime.agent_registry.agents[&cid].turn.work_status;
        if let Some(visible) = visible {
            assert_eq!(work.phase(), tau_proto::AgentWorkStatusPhase::Done);
            assert_eq!(work.title(), Some("Real"));
            assert_eq!(
                assistant_text_from_output_items(&canonical.output_items).as_deref(),
                Some(visible)
            );
            assert!(!canonical.accepted_trailer_text.is_empty());
            assert_eq!(
                tau_proto::response_trailer::provider_output(
                    &canonical.output_items,
                    &canonical.accepted_trailer_text
                ),
                original
            );
        } else {
            assert_eq!(
                work.phase(),
                tau_proto::AgentWorkStatusPhase::Unreported,
                "{messages:?}"
            );
            assert_eq!(canonical.output_items, original, "{messages:?}");
            assert!(canonical.accepted_trailer_text.is_empty(), "{messages:?}");
        }
    }
    assert!(
        !live
            .lock()
            .expect("observer frames")
            .iter()
            .any(|routed| matches!(
                peel_inner_event(&routed.frame),
                Some(Event::AgentAttentionRequested(_))
            ))
    );
    h.shutdown().expect("shutdown");
}

/// An exact current prompt snapshot without status must not inherit stale
/// status availability from a prior terminal.
#[test]
fn after_response_alert_prefers_frozen_status_absence_over_stale_terminal_state() {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path().join("state")).expect("start");
    let cid = ensure_test_user_agent(&mut h);
    let prompt_id = tau_proto::AgentPromptId::parse("ap-no-status").expect("prompt");
    h.prompt_coordination
        .prompt_runtime
        .tool_specs
        .insert(prompt_id.clone(), Vec::new());
    h.agent_runtime
        .agent_registry
        .agents
        .get_mut(&cid)
        .expect("agent")
        .turn
        .terminal_status_was_available = true;
    let alerts = path_std_collections::BTreeMap::from([(
        "working".to_owned(),
        tau_config::settings::ContextSizeAlert {
            threshold: path_tau_config_settings::ContextSizeAlertThreshold::new(100)
                .expect("positive test threshold"),
            enable: true,
            message: "working-only".to_owned(),
            when: tau_config::settings::ContextPolicyWhen {
                idle: None,
                at: path_tau_config_settings::ContextPolicyPoint::AfterResponse,
                statuses: Some(vec![tau_proto::AgentWorkStatusPhase::Working]),
            },
        },
    )]);
    h.queue_crossed_context_size_alerts_for_prompt(&cid, &prompt_id, Some(200), &alerts);
    assert!(
        h.agent_runtime.agent_registry.agents[&cid]
            .dispatch
            .pending_prompts
            .iter()
            .any(PendingPrompt::is_context_size_alert)
    );
    h.shutdown().expect("shutdown");
}

/// Unloading a watched target during context recovery must remove its current
/// provider snapshot and every subscription/dedupe bucket. The authoritative
/// watch operation must reject the stopped target without mutating any of its
/// five state maps, and reload must require one explicit fresh subscription.
/// A late terminal update must neither recreate stale reload state nor append
/// to the watcher.
#[test]
fn unloading_watched_agent_clears_status_and_stops_durable_fanout() {
    let td = TempDir::new().expect("tempdir");
    let mut h = echo_harness(td.path().join("state")).expect("start");
    let watched_cid = ensure_test_user_agent(&mut h);
    let watcher_cid = h.create_durable_user_agent(
        h.session_runtime.current_session_id.clone(),
        &h.config.selected_role.clone(),
    );
    let watched_id = durable_agent_id_for_conversation(&h, &watched_cid).to_string();
    let watcher_id = durable_agent_id_for_conversation(&h, &watcher_cid).to_string();
    h.set_agent_watch(
        &watcher_id,
        &watched_id,
        true,
        tau_proto::AgentWatchUpdateCause::AgentWatchEnable,
    );
    let session_id = h.session_runtime.current_session_id.clone();
    let status = |state| tau_proto::AgentWatchProviderStatusNotification {
        session_id: session_id.clone(),
        subscription_id: String::new(),
        turn_generation: tau_proto::AgentOuterTurnGeneration::from_raw(1),
        agent_prompt_id: test_agent_prompt_id("target-unload-prompt"),
        state,
        initial: false,
    };
    h.update_agent_watch_provider_status(
        &watched_id,
        status(tau_proto::AgentWatchProviderState::Retrying {
            category: tau_proto::AgentWatchProviderCategory::Transport,
            attempt: 1,
            next_retry_delay_secs: 1,
        }),
    );
    h.update_agent_watch_provider_status(
        &watched_id,
        status(tau_proto::AgentWatchProviderState::RecoveringContext { attempt: 2 }),
    );
    let retired_subscription = h.agent_runtime.agent_watch.subscriptions
        [&(watcher_id.clone(), watched_id.clone())]
        .clone();
    let snapshots_before_unload = event_log_events(&h)
        .iter()
        .filter(|event| {
            matches!(
                event,
                Event::AgentWatchesUpdated(snapshot)
                    if snapshot.watcher_id.as_str() == watcher_id
            )
        })
        .count();

    h.remove_agent(&watched_cid);
    assert!(h.watchers_for_agent(&watched_id).is_empty());
    assert!(
        !h.agent_runtime
            .agent_watch
            .provider_status
            .contains_key(&watched_id)
    );
    let watches_after_unload = h.agent_runtime.agent_watch.forward.clone();
    let watchers_after_unload = h.agent_runtime.agent_watch.reverse.clone();
    let subscriptions_after_unload = h.agent_runtime.agent_watch.subscriptions.clone();
    let provider_status_after_unload = h.agent_runtime.agent_watch.provider_status.clone();
    let provider_deliveries_after_unload = h.agent_runtime.agent_watch.provider_deliveries.clone();
    let enable_error = path_crate_internal_tools::InternalToolHost::new(&mut h)
        .try_set_agent_watch(
            &watcher_id,
            &watched_id,
            true,
            tau_proto::AgentWatchUpdateCause::AgentWatchEnable,
        )
        .expect_err("an unloaded target must reject a new watch");
    assert!(enable_error.contains("not live"));
    assert_eq!(h.agent_runtime.agent_watch.forward, watches_after_unload);
    assert_eq!(h.agent_runtime.agent_watch.reverse, watchers_after_unload);
    assert_eq!(
        h.agent_runtime.agent_watch.subscriptions,
        subscriptions_after_unload
    );
    assert_eq!(
        h.agent_runtime.agent_watch.provider_status,
        provider_status_after_unload
    );
    assert_eq!(
        h.agent_runtime.agent_watch.provider_deliveries,
        provider_deliveries_after_unload
    );
    let unknown_error = path_crate_internal_tools::InternalToolHost::new(&mut h)
        .try_set_agent_watch(
            &watcher_id,
            "agent-never-loaded",
            true,
            tau_proto::AgentWatchUpdateCause::AgentWatchEnable,
        )
        .expect_err("an unknown target must reject a new watch");
    assert!(unknown_error.contains("unknown agent"));
    assert_eq!(h.agent_runtime.agent_watch.forward, watches_after_unload);
    assert_eq!(h.agent_runtime.agent_watch.reverse, watchers_after_unload);
    assert_eq!(
        h.agent_runtime.agent_watch.subscriptions,
        subscriptions_after_unload
    );
    assert_eq!(
        h.agent_runtime.agent_watch.provider_status,
        provider_status_after_unload
    );
    assert_eq!(
        h.agent_runtime.agent_watch.provider_deliveries,
        provider_deliveries_after_unload
    );
    // Exercise the local fallback after the committed unload reaction.
    h.retire_agent_watch_endpoint(
        &watched_id,
        Some(tau_proto::AgentWatchLifecycleReason::UnexpectedUnload),
    );
    let lifecycle_messages: Vec<_> = session_agent_message_received_events(&h)
        .into_iter()
        .filter(|message| {
            message.recipient_id.as_str() == watcher_id
                && message.sender_id.as_str() == watched_id
                && message.kind == tau_proto::AgentMessageKind::WatchLifecycle
        })
        .collect();
    assert_eq!(
        lifecycle_messages.len(),
        1,
        "the committed unload must notify a surviving watcher exactly once"
    );
    assert_eq!(lifecycle_messages[0].message.body(), "");
    assert_eq!(
        lifecycle_messages[0].watch_lifecycle,
        Some(tau_proto::AgentWatchLifecycleNotification {
            state: tau_proto::AgentWatchLifecycleState::Stopped,
            reason: tau_proto::AgentWatchLifecycleReason::UnexpectedUnload,
        })
    );
    let durable_before = h
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(&watcher_id)
        .expect("watcher durable log")
        .len();
    h.update_agent_watch_provider_status(
        &watched_id,
        status(tau_proto::AgentWatchProviderState::TerminalError {
            failure_kind: tau_proto::ProviderFailureKind::ContextWindowExceeded,
            attempt: 2,
        }),
    );
    assert!(
        h.publish_agent_watch_response_from_agent(
            &watched_cid,
            watcher_id.clone(),
            "late final response".to_owned(),
        )
        .is_err(),
        "an unloaded sender cannot publish final-response watch content"
    );

    assert_eq!(
        h.session_runtime
            .agent_store
            .snapshot_agent_events_for_test(&watcher_id)
            .expect("watcher durable log")
            .len(),
        durable_before,
        "post-unload terminal status must not append a recipient fact"
    );
    assert!(
        !h.agent_runtime
            .agent_watch
            .provider_status
            .contains_key(&watched_id)
    );
    assert!(h.watchers_for_agent(&watched_id).is_empty());
    assert!(
        h.agent_runtime
            .agent_watch
            .subscriptions
            .keys()
            .all(|(_, watched)| watched != &watched_id)
    );
    assert!(h.agent_runtime.agent_watch.provider_deliveries.is_empty());
    assert_eq!(h.agent_watch_provider_status_summary(&watched_id), None);
    let replacement_snapshots: Vec<_> = event_log_events(&h)
        .into_iter()
        .filter_map(|event| match event {
            Event::AgentWatchesUpdated(snapshot) if snapshot.watcher_id.as_str() == watcher_id => {
                Some(snapshot)
            }
            _ => None,
        })
        .skip(snapshots_before_unload)
        .collect();
    assert_eq!(replacement_snapshots.len(), 1);
    assert!(replacement_snapshots[0].watched_agent_ids.is_empty());
    assert_eq!(
        replacement_snapshots[0].cause,
        tau_proto::AgentWatchUpdateCause::WatcherPruned
    );

    let reloaded_cid = h.create_durable_user_agent(
        h.session_runtime.current_session_id.clone(),
        &h.config.selected_role.clone(),
    );
    let minted_id = durable_agent_id_for_conversation(&h, &reloaded_cid).to_string();
    h.agent_runtime
        .agent_registry
        .agent_routes
        .remove(minted_id.as_str());
    h.agent_runtime
        .agent_registry
        .agents
        .get_mut(&reloaded_cid)
        .expect("reloaded agent")
        .identity
        .agent_id = Some(crate::parse_agent_id(&watched_id));
    h.agent_runtime
        .agent_registry
        .agent_routes
        .insert(crate::parse_agent_id(&watched_id), reloaded_cid.clone());
    h.ensure_loaded_agent_for_agent(&reloaded_cid, &crate::parse_agent_id(&watched_id));
    assert!(h.watchers_for_agent(&watched_id).is_empty());
    assert_eq!(h.agent_watch_provider_status_summary(&watched_id), None);
    assert!(
        !h.agent_runtime
            .agent_watch
            .forward
            .contains_key(&watcher_id)
    );
    path_crate_internal_tools::InternalToolHost::new(&mut h)
        .try_set_agent_watch(
            &watcher_id,
            &watched_id,
            true,
            tau_proto::AgentWatchUpdateCause::AgentWatchEnable,
        )
        .expect("a freshly reloaded live target accepts a new watch");
    assert_eq!(h.watchers_for_agent(&watched_id), vec![watcher_id.clone()]);
    assert_eq!(h.agent_runtime.agent_watch.subscriptions.len(), 1);
    assert_ne!(
        h.agent_runtime.agent_watch.subscriptions[&(watcher_id.clone(), watched_id.clone())],
        retired_subscription,
        "same-session reload requires a freshly minted subscription"
    );
    h.shutdown().expect("shutdown");
}

/// Restart must preserve an already delivered provider-status fact as
/// transcript context without reconstructing memory-only retry state or
/// re-fanning it out.
#[test]
fn agent_watch_provider_status_replay_preserves_context_without_refanout() {
    let td = TempDir::new().expect("tempdir");
    let sp = td.path().join("state");
    let (watched_id, watcher_id);
    {
        let mut h = echo_harness(&sp).expect("start");
        let watched_cid = ensure_test_user_agent(&mut h);
        let watcher_cid = h.create_durable_user_agent(
            h.session_runtime.current_session_id.clone(),
            &h.config.selected_role.clone(),
        );
        watched_id = durable_agent_id_for_conversation(&h, &watched_cid).to_string();
        watcher_id = durable_agent_id_for_conversation(&h, &watcher_cid).to_string();
        h.agent_runtime
            .agent_registry
            .agents
            .get_mut(&watcher_cid)
            .expect("watcher")
            .turn
            .turn_state = AgentTurnState::AgentThinking {
            agent_prompt_id: test_agent_prompt_id("watcher-busy"),
        };
        h.set_agent_watch(
            &watcher_id,
            &watched_id,
            true,
            tau_proto::AgentWatchUpdateCause::AgentWatchEnable,
        );
        h.update_agent_watch_provider_status(
            &watched_id,
            tau_proto::AgentWatchProviderStatusNotification {
                session_id: h.session_runtime.current_session_id.clone(),
                subscription_id: String::new(),
                turn_generation: tau_proto::AgentOuterTurnGeneration::from_raw(1),
                agent_prompt_id: test_agent_prompt_id("sp-replay-status"),
                state: tau_proto::AgentWatchProviderState::Retrying {
                    category: tau_proto::AgentWatchProviderCategory::Throttle,
                    attempt: 8,
                    next_retry_delay_secs: 9,
                },
                initial: false,
            },
        );
        h.shutdown().expect("shutdown");
    }
    wait_for_session_unlock(&sp, "s1");

    let mut resumed =
        echo_harness_with_start_reason("s1", &sp, tau_proto::SessionStartReason::Resume)
            .expect("resume");
    assert!(resumed.agent_runtime.agent_watch.provider_status.is_empty());
    assert!(
        resumed
            .agent_runtime
            .agent_watch
            .provider_deliveries
            .is_empty()
    );
    assert!(resumed.agent_runtime.agent_watch.forward.is_empty());
    let watcher_cid = resumed
        .agent_runtime
        .agent_registry
        .agent_routes
        .get(watcher_id.as_str())
        .cloned()
        .expect("watcher restored");
    assert!(
        agent_tree_for_conversation(&resumed, &watcher_cid)
            .nodes()
            .iter()
            .any(|node| matches!(
                &node.entry,
                AgentEntry::AgentMessage {
                    kind: tau_proto::AgentMessageKind::WatchProviderStatus,
                    watch_provider_status: Some(status),
                    watch_work_status,
                    watch_long_wait,
                    ..
                } if status.agent_prompt_id.as_str() == "sp-replay-status"
                    && watch_work_status.is_none()
                    && watch_long_wait.is_none()
            )),
        "durable live status remains transcript context"
    );
    assert!(
        resumed.agent_runtime.agent_registry.agents[&watcher_cid]
            .dispatch
            .pending_prompts
            .is_empty(),
        "replay must not queue the historical status as fresh model input"
    );
    resumed
        .handle_authenticated_ui_prompt_submitted(
            crate::harness::harness_connection_id(),
            UiPromptSubmitted {
                response_schema: None,
                delivery_delay: None,
                literal: false,
                session_id: test_session_id("s1"),
                text: "continue after restart".to_owned(),
                agent_id: crate::parse_agent_id(&watcher_id),
                message_class: tau_proto::PromptMessageClass::User,
                originator: tau_proto::PromptOriginator::User,
                ctx_id: None,
            },
        )
        .expect("activate restored watcher");
    let prompt = read_nth_prompt_created(&resumed, 0);
    let context = serde_json::to_string(&prompt.context).expect("serialize prompt context");
    assert_eq!(
        context.matches("status=\\\"retrying\\\"").count(),
        1,
        "durable status appears exactly once in the next provider context"
    );
    resumed.shutdown().expect("shutdown");
}

/// A watch receives nonactivating current status and isolated live transitions.
#[test]
fn agent_watch_reports_structured_work_status() {
    let td = TempDir::new().expect("tempdir");
    let sp = td.path().join("state");
    let mut h = echo_harness(&sp).expect("start");
    h.config
        .accepted_harness_settings
        .notification_delivery
        .status = HarnessSettings::built_in().notification_delivery.status;
    let watched_cid = ensure_test_user_agent(&mut h);
    let watcher_cid = h.create_durable_user_agent(
        h.session_runtime.current_session_id.clone(),
        &h.config.selected_role.clone(),
    );
    let watched_id = durable_agent_id_for_conversation(&h, &watched_cid).to_string();
    let watcher_id = durable_agent_id_for_conversation(&h, &watcher_cid).to_string();
    h.set_agent_watch(
        &watcher_id,
        &watched_id,
        true,
        tau_proto::AgentWatchUpdateCause::AgentWatchEnable,
    );
    let initial = session_agent_message_received_events(&h)
        .into_iter()
        .find(|message| message.kind == tau_proto::AgentMessageKind::WatchWorkStatus)
        .and_then(|message| message.watch_work_status)
        .expect("initial status");
    assert!(initial.initial);
    assert_eq!(
        initial.work_status.phase(),
        tau_proto::AgentWorkStatusPhase::Unreported
    );
    assert!(
        h.agent_runtime.agent_registry.agents[&watcher_cid]
            .dispatch
            .pending_prompts
            .is_empty()
    );

    assert!(
        h.report_agent_work_status(
            &watched_cid,
            crate::WorkStatusReport::new(
                tau_proto::AgentWorkStatusPhase::Working,
                "  trace lifecycle  ".to_owned()
            )
            .expect("valid work status report"),
        )
        .expect("status report")
    );
    assert!(
        !h.report_agent_work_status(
            &watched_cid,
            crate::WorkStatusReport::new(
                tau_proto::AgentWorkStatusPhase::Working,
                "trace lifecycle".to_owned()
            )
            .expect("valid work status report"),
        )
        .expect("idempotent status report")
    );
    let live: Vec<_> = session_agent_message_received_events(&h)
        .into_iter()
        .filter(|message| message.kind == tau_proto::AgentMessageKind::WatchWorkStatus)
        .collect();
    assert_eq!(live.len(), 2, "identical updates do not fan out");
    let update = live[1].watch_work_status.as_ref().expect("live status");
    assert!(!update.initial);
    assert_eq!(
        update.status_epoch,
        tau_proto::AgentWorkStatusEpoch::from_raw(1)
    );
    assert_eq!(update.work_status.title(), Some("trace lifecycle"));
    let roster = h
        .build_session_agent_list(
            &h.session_runtime.current_session_id,
            tau_proto::SessionAgentListScope::Current,
        )
        .expect("current roster");
    let listed = roster
        .iter()
        .find(|entry| entry.agent_id.as_str() == watched_id)
        .expect("watched agent is listed");
    assert_eq!(listed.work_status.as_ref(), Some(&update.work_status));
    let report = crate::WorkStatusReport::new(
        tau_proto::AgentWorkStatusPhase::Working,
        "  trace lifecycle  ".to_owned(),
    )
    .expect("normalized ingress report");
    assert_eq!(report.snapshot(), update.work_status);

    let late_cid = h.create_durable_user_agent(
        h.session_runtime.current_session_id.clone(),
        &h.config.selected_role.clone(),
    );
    let late_id = durable_agent_id_for_conversation(&h, &late_cid).to_string();
    h.set_agent_watch(
        &late_id,
        &watched_id,
        true,
        tau_proto::AgentWatchUpdateCause::AgentWatchEnable,
    );
    let late = session_agent_message_received_events(&h)
        .into_iter()
        .filter(|message| {
            message.kind == tau_proto::AgentMessageKind::WatchWorkStatus
                && message.recipient_id.as_str() == late_id
        })
        .collect::<Vec<_>>();
    assert_eq!(late.len(), 1);
    let late_status = late[0]
        .watch_work_status
        .as_ref()
        .expect("late current status");
    assert!(late_status.initial);
    assert_eq!(late_status.work_status, update.work_status);
    h.shutdown().expect("shutdown");
}

/// Watch a second agent from the resumable primary agent. The quiet provider
/// fixture sets all notification delays to zero.
fn watch_test_worker(h: &mut Harness) -> (AgentId, AgentId) {
    let watcher = ensure_test_user_agent(h);
    let worker = h.create_durable_user_agent(
        h.session_runtime.current_session_id.clone(),
        &h.config.selected_role.clone(),
    );
    h.set_agent_watch(
        durable_agent_id_for_conversation(h, &watcher).as_str(),
        durable_agent_id_for_conversation(h, &worker).as_str(),
        true,
        tau_proto::AgentWatchUpdateCause::AgentWatchEnable,
    );
    (watcher, worker)
}

/// Even with immediate status delivery, progress only accompanies authorized
/// work, including after recovering uncovered receives.
#[test]
fn watch_progress_stays_passive_until_other_input_live_and_after_restart() {
    use tau_proto::AgentWorkStatusPhase::{Waiting, Working};

    for restart in [false, true] {
        let td = TempDir::new().expect("temp");
        let mut h = quiet_provider_harness(td.path()).expect("harness");
        let (watcher, worker) = watch_test_worker(&mut h);
        let target = durable_agent_id_for_conversation(&h, &watcher);
        for (phase, title) in [(Working, "prepare-patch"), (Waiting, "await-review")] {
            h.report_agent_work_status(
                &worker,
                crate::WorkStatusReport::new(phase, title.to_owned()).expect("status"),
            )
            .expect("report");
        }
        if restart {
            h.shutdown().expect("flush");
            h = quiet_provider_harness_with_start_reason(
                td.path(),
                tau_proto::SessionStartReason::Resume,
            )
            .expect("resume");
        }
        h.process_notification_delivery_deadlines_at(Instant::now() + Duration::from_secs(86_400));
        h.try_advance_queue();
        assert_eq!(
            event_log_count(&h, |e| matches!(e, Event::AgentPromptCreated(_))),
            0
        );
        h.publish_agent_delivery_with_advice(
            &watcher,
            target.to_string(),
            "independent-trigger".into(),
            tau_proto::AgentMessageKind::Message,
            Some(Duration::ZERO),
        )
        .expect("trigger");
        let prompt = serde_json::to_string(&read_nth_prompt_created(&h, 0)).expect("prompt");
        for title in ["prepare-patch", "await-review", "independent-trigger"] {
            assert_eq!(
                prompt.matches(title).count(),
                1,
                "{title}, restart={restart}"
            );
        }
    }
}

/// Progress leaves the watcher suspended, while both actionable phases
/// interrupt its wait under immediate status delivery.
#[test]
fn watch_progress_preserves_input_wait_until_done_or_blocked() {
    use tau_proto::AgentWorkStatusPhase::{Blocked, Done, Waiting, Working};

    for terminal in [Done, Blocked] {
        let td = TempDir::new().expect("temp");
        let mut h = quiet_provider_harness(td.path()).expect("harness");
        let (watcher, worker) = watch_test_worker(&mut h);
        h.handle_wait_tool_call(
            &watcher,
            &wait_input_call("watch-wait"),
            ToolName::new("wait"),
        )
        .expect("install wait");
        for phase in [Working, Waiting, terminal] {
            h.report_agent_work_status(
                &worker,
                crate::WorkStatusReport::new(phase, "review".to_owned()).expect("status"),
            )
            .expect("report");
            h.process_notification_delivery_deadlines_at(Instant::now());
            assert_eq!(
                h.input_wait_pending_for(&watcher),
                phase != terminal,
                "{phase:?}"
            );
        }
    }
}

/// Watch prompts activate like direct messages and final responses, while
/// status/progress notifications remain isolated.
#[test]
fn agent_message_status_activation_class_covers_watch_prompt() {
    let make = |kind| tau_proto::AgentMessageReceived {
        delivery_delay: None,
        peer_address: None,
        intended_recipient: None,
        route_request: None,
        peer_review: None,
        message_id: "message-1".parse().expect("message id"),
        sender_id: "sender".parse().expect("sender id"),
        sender_session_id: None,
        cli_origin: None,
        recipient_id: "recipient".parse().expect("recipient id"),
        kind,
        watch_provider_status: None,
        watch_work_status: None,
        watch_long_wait: None,
        watch_lifecycle: None,
        sender_notice: None,
        recipient_notice: None,
        message: String::new().into(),
    };
    for kind in [
        tau_proto::AgentMessageKind::Message,
        tau_proto::AgentMessageKind::WatchResponse,
        tau_proto::AgentMessageKind::WatchPrompt,
    ] {
        assert_eq!(
            agent_message_activation_class(&make(kind)),
            Some(crate::agent::AgentMessageActivationClass::OrdinaryAgentInput)
        );
    }
}

/// Isolated watched-agent progress remains model-visible without steering the
/// watcher to report Working for activity that is not user-addressed work.
#[test]
fn isolated_watch_notification_does_not_request_status_acknowledgement() {
    let td = TempDir::new().expect("tempdir");
    let sp = td.path().join("state");
    let mut h = echo_harness(&sp).expect("start");
    let cid = ensure_test_user_agent(&mut h);
    let prompt_id = test_agent_prompt_id("isolated-watch-status");
    h.prompt_coordination
        .prompt_runtime
        .trailer_prompts
        .status
        .insert(prompt_id.clone());
    h.prompt_coordination
        .prompt_runtime
        .tool_specs
        .insert(prompt_id.clone(), vec![shared_test_tool_spec("skill")]);
    h.prompt_coordination
        .prompt_runtime
        .record_tool_call_prompt("isolated-watch-call".into(), prompt_id);
    h.agent_runtime
        .agent_registry
        .agents
        .get_mut(&cid)
        .expect("agent")
        .turn
        .lifecycle_notification_only_turn = true;
    h.execute_agent_tool_call(
        &cid,
        &AgentToolCall {
            call_ref: None,
            id: "isolated-watch-call".into(),
            name: ToolName::new("skill"),
            tool_type: tau_proto::ToolType::Function,
            arguments: CborValue::Map(vec![(
                CborValue::Text("query".to_owned()),
                CborValue::Text("dpc".to_owned()),
            )]),
        },
    )
    .expect("admit isolated substantive call");

    h.queue_working_reminder_if_needed(&cid);
    h.agent_runtime
        .agent_registry
        .agents
        .get_mut(&cid)
        .expect("agent")
        .turn
        .lifecycle_notification_only_turn = false;
    h.queue_working_reminder_if_needed(&cid);

    assert!(
        h.agent_runtime.agent_registry.agents[&cid]
            .dispatch
            .pending_prompts
            .is_empty(),
        "isolated watched-agent progress must not demand Working status"
    );
    h.shutdown().expect("shutdown");
}

/// Work-status fanout follows only the direct watch edge and cannot cascade.
#[test]
fn watch_chain_work_status_does_not_cascade() {
    let td = TempDir::new().expect("tempdir");
    let sp = td.path().join("state");
    let mut h = echo_harness(&sp).expect("start");
    let b_cid = ensure_test_user_agent(&mut h);
    let a_cid = h.create_durable_user_agent(
        h.session_runtime.current_session_id.clone(),
        &h.config.selected_role.clone(),
    );
    let c_cid = h.create_durable_user_agent(
        h.session_runtime.current_session_id.clone(),
        &h.config.selected_role.clone(),
    );
    let a_id = durable_agent_id_for_conversation(&h, &a_cid).to_string();
    let b_id = durable_agent_id_for_conversation(&h, &b_cid).to_string();
    let c_id = durable_agent_id_for_conversation(&h, &c_cid).to_string();
    h.set_agent_watch(
        &a_id,
        &b_id,
        true,
        tau_proto::AgentWatchUpdateCause::AgentWatchEnable,
    );
    h.set_agent_watch(
        &c_id,
        &a_id,
        true,
        tau_proto::AgentWatchUpdateCause::AgentWatchEnable,
    );
    h.report_agent_work_status(
        &b_cid,
        crate::WorkStatusReport::new(
            tau_proto::AgentWorkStatusPhase::Working,
            "direct".to_owned(),
        )
        .expect("valid work status report"),
    )
    .expect("report");
    let live: Vec<_> = session_agent_message_received_events(&h)
        .into_iter()
        .filter(|message| {
            message.kind == tau_proto::AgentMessageKind::WatchWorkStatus
                && message
                    .watch_work_status
                    .as_ref()
                    .is_some_and(|status| !status.initial)
        })
        .collect();
    assert_eq!(live.len(), 1);
    assert_eq!(live[0].recipient_id.as_str(), a_id);
    h.shutdown().expect("shutdown");
}

#[test]
fn watch_chain_provider_status_turn_does_not_fan_out_final_response() {
    let td = TempDir::new().expect("tempdir");
    let sp = td.path().join("state");
    let mut h = echo_harness(&sp).expect("start");
    h.config
        .accepted_harness_settings
        .agent_watch_retry_notification_threshold = AgentWatchRetryNotificationPolicy::from_raw(0);
    h.config.selected_model = Some("test/model".into());
    let a_cid = ensure_test_user_agent(&mut h);
    let b_cid = h.create_durable_user_agent(
        h.session_runtime.current_session_id.clone(),
        &h.config.selected_role.clone(),
    );
    let c_cid = h.create_durable_user_agent(
        h.session_runtime.current_session_id.clone(),
        &h.config.selected_role.clone(),
    );
    let a_id = durable_agent_id_for_conversation(&h, &a_cid).to_string();
    let b_id = durable_agent_id_for_conversation(&h, &b_cid).to_string();
    let c_id = durable_agent_id_for_conversation(&h, &c_cid).to_string();
    h.set_agent_watch(
        &a_id,
        &b_id,
        true,
        tau_proto::AgentWatchUpdateCause::AgentWatchEnable,
    );
    h.set_agent_watch(
        &b_id,
        &c_id,
        true,
        tau_proto::AgentWatchUpdateCause::AgentWatchEnable,
    );

    h.update_agent_watch_provider_status(
        &c_id,
        tau_proto::AgentWatchProviderStatusNotification {
            session_id: h.session_runtime.current_session_id.clone(),
            subscription_id: String::new(),
            turn_generation: tau_proto::AgentOuterTurnGeneration::from_raw(1),
            agent_prompt_id: test_agent_prompt_id("sp-a-retry"),
            state: tau_proto::AgentWatchProviderState::Retrying {
                category: tau_proto::AgentWatchProviderCategory::Transport,
                attempt: 1,
                next_retry_delay_secs: 1,
            },
            initial: false,
        },
    );
    h.process_notification_delivery_deadlines_at(Instant::now() + Duration::from_millis(120_000));
    let response_prompt_id = match &h.agent_runtime.agent_registry.agents[&b_cid]
        .turn
        .turn_state
    {
        AgentTurnState::AgentThinking { agent_prompt_id } => agent_prompt_id.clone(),
        state => panic!("status notification should dispatch b: {state:?}"),
    };
    assert!(
        h.agent_runtime.agent_registry.agents[&b_cid]
            .turn
            .lifecycle_notification_only_turn
    );
    h.handle_provider_response_finished(provider_text_response(
        &response_prompt_id,
        crate::parse_agent_id(&b_id),
        "acknowledged status",
    ))
    .expect("finish status-only turn");

    assert!(
        !session_agent_message_received_events(&h)
            .iter()
            .any(|message| {
                message.kind == tau_proto::AgentMessageKind::WatchResponse
                    && message.sender_id.as_str() == b_id
                    && message.recipient_id.as_str() == a_id
            }),
        "successful status-only completion must not cascade up the watch chain"
    );
    h.shutdown().expect("shutdown");
}

/// Both reminder paths use the same phase-neutral wording.
#[test]
fn status_reminder_counts_substantive_rounds_per_wake() {
    const ADVISORY: &str = "Reminder: if you’re doing sustained work, report `working` now.";
    let td = TempDir::new().expect("tempdir");
    let mut h = echo_harness(td.path().join("state")).expect("start");
    enable_test_role_tools(&mut h, &["self_info"]);
    h.install_internal_tool_handlers(vec![path_std_sync::Arc::new(RejectingStatusTool)]);
    let cid = ensure_test_user_agent(&mut h);
    let id = durable_agent_id_for_conversation(&h, &cid);
    connect_ready_configured_extension(
        &mut h,
        "work-tool",
        "work-tool",
        tau_proto::ClientKind::Tool,
    );
    let tool_connection = crate::test_connection_id("work-tool");
    h.extensions
        .entries
        .get_mut(&tool_connection)
        .expect("extension")
        .tool_prefix = Some(tau_proto::ToolNamePrefix::parse("ops").expect("prefix"));
    for tool in ["ops_do_work", "ops_timer", "ops_papercut"] {
        h.tool_routing
            .registry
            .register(&tool_connection, shared_test_tool_spec(tool));
    }
    let mut prompt_index = 0;
    let done = Some("tau-status: done - Reported");
    let turns: &[&[(_, _, usize)]] = &[
        &[
            (
                done,
                &["ops_do_work", "ops_do_work", "ops_do_work", "self_info"][..],
                0,
            ),
            (None, &["ops_do_work"], 0),
        ],
        &[
            (None, &["ops_do_work"], 0), // new wake, despite two rounds in the previous one
            (None, &["self_info", "ops_timer", "ops_papercut"], 0),
            (None, &["ops_do_work", "ops_timer"], 0),
            (done, &["ops_do_work"], 1), // reaffirming Done doesn't hide sustained work
            (done, &["ops_do_work"], 1),
        ],
        &[
            (None, &["ops_do_work"], 1),
            (None, &["ops_do_work"], 1),
            (None, &["ops_do_work"], 2),
        ],
        &[
            (None, &["ops_do_work"], 2),
            (None, &["ops_do_work"], 2),
            (None, &["ops_do_work"], 2), // ignored notice still suppresses duplicates
            (Some("tau-status: waiting - Waiting"), &["self_info"], 2),
            (Some("tau-status: working - Resumed"), &["ops_do_work"], 2),
        ],
    ];
    for (turn, rounds) in turns.iter().enumerate() {
        h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("work".into()))
            .expect("dispatch");
        for (round, &(trailer, tools, expected)) in rounds.iter().enumerate() {
            let prompt = read_nth_prompt_created(&h, prompt_index);
            let calls: Vec<_> = tools
                .iter()
                .enumerate()
                .map(|(idx, &tool)| (format!("work-{turn}-{round}-{idx}"), tool))
                .collect();
            let mut response = provider_tool_response(
                &prompt,
                &calls[0].0,
                calls[0].1,
                CborValue::Map(Vec::new()),
            );
            for (call, tool) in &calls[1..] {
                response.output_items.extend(
                    provider_tool_response(&prompt, call, tool, CborValue::Map(Vec::new()))
                        .output_items,
                );
            }
            if let Some(text) = trailer {
                response.output_items.extend(
                    provider_text_response(&prompt.agent_prompt_id, id.clone(), text).output_items,
                );
            }
            h.handle_provider_response_finished(response)
                .expect("tool round");
            for (call, tool) in calls
                .iter()
                .rev()
                .filter(|(_, tool)| tool.starts_with("ops_"))
            {
                h.handle_extension_event_inner(
                    &tool_connection,
                    Event::ToolResultReported(final_tool_result(call, tool, "finished")),
                )
                .expect("complete extension tool in reverse order");
            }
            prompt_index += 1;
            assert_eq!(
                event_log_count(
                    &h,
                    |event| matches!(event, Event::AgentPromptSteered(p) if p.agent_id == id && p.text == ADVISORY)
                ),
                expected,
                "turn={turn} round={round}"
            );
        }
        let prompt = read_nth_prompt_created(&h, prompt_index);
        h.handle_provider_response_finished(provider_text_response(
            &prompt.agent_prompt_id,
            id.clone(),
            "Finished.",
        ))
        .expect("finish");
        assert_eq!(
            event_log_count(
                &h,
                |event| matches!(event, Event::ProviderResponseFinished(r)
            if r.agent_prompt_id == prompt.agent_prompt_id && r.final_status_disposition == tau_proto::FinalStatusDisposition::Accepted)
            ),
            1
        );
        prompt_index += 1;
    }
    assert_eq!(
        h.agent_runtime.agent_registry.agents[&cid]
            .turn
            .work_status
            .phase(),
        tau_proto::AgentWorkStatusPhase::Working
    );
    h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("finish resumed work".into()))
        .expect("next turn");
    let prompt = read_nth_prompt_created(&h, prompt_index);
    h.handle_provider_response_finished(provider_text_response(
        &prompt.agent_prompt_id,
        id.clone(),
        "Finished.",
    ))
    .expect("challenge inherited Working");
    assert_eq!(
        event_log_count(
            &h,
            |event| matches!(event, Event::AgentPromptSteered(p) if p.agent_id == id && p.text == WORKING_FINAL_STATUS_REMINDER)
        ),
        1
    );
    h.shutdown().expect("shutdown");
}

/// Harness calls and rejected calls leave the advisory count unchanged.
#[test]
fn housekeeping_tool_admission_does_not_request_working_reminder() {
    let td = TempDir::new().expect("tempdir");
    let sp = td.path().join("state");
    let mut h = echo_harness(&sp).expect("start");
    let cid = ensure_test_user_agent(&mut h);
    let unavailable_prompt = test_agent_prompt_id("working-reminder-status-unavailable");
    h.prompt_coordination.prompt_runtime.tool_specs.insert(
        unavailable_prompt.clone(),
        vec![shared_test_tool_spec("skill")],
    );
    let unavailable_surface_call = AgentToolCall {
        call_ref: None,
        id: "status-unavailable-work".into(),
        name: ToolName::new("skill"),
        tool_type: tau_proto::ToolType::Function,
        arguments: CborValue::Map(vec![(
            CborValue::Text("query".to_owned()),
            CborValue::Text("dpc".to_owned()),
        )]),
    };
    h.prompt_coordination
        .prompt_runtime
        .record_tool_call_prompt(unavailable_surface_call.id.clone(), unavailable_prompt);
    {
        let status = &mut h
            .agent_runtime
            .agent_registry
            .agents
            .get_mut(&cid)
            .expect("agent")
            .turn
            .work_status;
        assert!(!status.record_input_wait_timeout());
        assert!(!status.record_input_wait_timeout());
        assert!(status.record_input_wait_timeout());
    }
    h.execute_agent_tool_call(&cid, &unavailable_surface_call)
        .expect("accept status-unavailable skill");
    assert!(
        !h.agent_runtime
            .agent_registry
            .agents
            .get_mut(&cid)
            .expect("agent")
            .turn
            .work_status
            .take_working_reminder()
    );
    {
        let status = &mut h
            .agent_runtime
            .agent_registry
            .agents
            .get_mut(&cid)
            .expect("agent")
            .turn
            .work_status;
        assert!(!status.record_input_wait_timeout());
        assert!(!status.record_input_wait_timeout());
        assert!(
            status.record_input_wait_timeout(),
            "status-unavailable substantive admission resets the wait guard"
        );
    }

    let prompt_id = test_agent_prompt_id("working-reminder-admission");
    h.prompt_coordination
        .prompt_runtime
        .trailer_prompts
        .status
        .insert(prompt_id.clone());
    h.prompt_coordination.prompt_runtime.tool_specs.insert(
        prompt_id.clone(),
        vec![
            shared_test_tool_spec("skill"),
            shared_test_tool_spec("wait"),
        ],
    );
    let call = AgentToolCall {
        call_ref: None,
        id: "accepted-task-work".into(),
        name: ToolName::new("skill"),
        tool_type: tau_proto::ToolType::Function,
        arguments: CborValue::Map(vec![(
            CborValue::Text("query".to_owned()),
            CborValue::Text("dpc".to_owned()),
        )]),
    };
    h.prompt_coordination
        .prompt_runtime
        .record_tool_call_prompt(call.id.clone(), prompt_id.clone());
    h.execute_agent_tool_call(&cid, &call)
        .expect("accept skill call");
    assert!(
        !h.agent_runtime
            .agent_registry
            .agents
            .get_mut(&cid)
            .expect("agent")
            .turn
            .work_status
            .take_working_reminder()
    );

    let wait = AgentToolCall {
        call_ref: None,
        id: "lifecycle-wait".into(),
        name: ToolName::new("wait"),
        tool_type: tau_proto::ToolType::Function,
        arguments: CborValue::Map(vec![(
            CborValue::Text("timeout_minutes".to_owned()),
            CborValue::Integer(1.into()),
        )]),
    };
    h.prompt_coordination
        .prompt_runtime
        .record_tool_call_prompt(wait.id.clone(), prompt_id.clone());
    h.execute_agent_tool_call(&cid, &wait)
        .expect("accept lifecycle wait");
    assert_eq!(
        event_log_count(&h, |event| matches!(
            event,
            Event::ToolStarted(started)
                if started.call_id == wait.id && started.tool_name.as_str() == "wait"
        )),
        1,
        "the frozen prompt admits the lifecycle wait"
    );
    assert!(
        !h.agent_runtime
            .agent_registry
            .agents
            .get_mut(&cid)
            .expect("agent")
            .turn
            .work_status
            .take_working_reminder()
    );

    let unavailable = AgentToolCall {
        id: "rejected-task-work".into(),
        name: ToolName::new("unknown_tool"),
        ..call
    };
    h.prompt_coordination
        .prompt_runtime
        .record_tool_call_prompt(unavailable.id.clone(), prompt_id);
    h.execute_agent_tool_call(&cid, &unavailable)
        .expect("reject unknown call in band");
    assert!(
        !h.agent_runtime
            .agent_registry
            .agents
            .get_mut(&cid)
            .expect("agent")
            .turn
            .work_status
            .take_working_reminder()
    );

    h.install_internal_tool_handlers(vec![std::sync::Arc::new(RejectingStatusTool)]);
    let rejected_status_prompt = test_agent_prompt_id("working-reminder-rejected-status");
    h.prompt_coordination
        .prompt_runtime
        .tool_specs
        .insert(rejected_status_prompt.clone(), Vec::new());
    let rejected_status = AgentToolCall {
        call_ref: None,
        id: "rejected-status-only".into(),
        name: ToolName::new("status"),
        tool_type: tau_proto::ToolType::Function,
        arguments: CborValue::Map(vec![
            (
                CborValue::Text("state".to_owned()),
                CborValue::Text("invalid".to_owned()),
            ),
            (
                CborValue::Text("task_name".to_owned()),
                CborValue::Text("Rejected status-only round".to_owned()),
            ),
        ]),
    };
    h.prompt_coordination
        .prompt_runtime
        .record_tool_call_prompt(rejected_status.id.clone(), rejected_status_prompt);
    h.execute_agent_tool_call(&cid, &rejected_status)
        .expect("settle rejected status-only call");
    h.queue_working_reminder_if_needed(&cid);
    assert!(
        h.agent_runtime.agent_registry.agents[&cid]
            .dispatch
            .pending_prompts
            .iter()
            .all(|prompt| prompt.text != STATUS_REMINDER),
        "a rejected status-only round must not queue a Working reminder"
    );
    h.shutdown().expect("shutdown");
}

/// Cancelling a substantive nonworking round retires its reminder obligation,
/// so a later exempt round cannot inherit it.
#[test]
fn cancelled_tool_round_does_not_leak_working_reminder() {
    let td = TempDir::new().expect("tempdir");
    let mut h = echo_harness(td.path().join("state")).expect("start");
    enable_test_role_tools(&mut h, &["self_info"]);
    h.install_internal_tool_handlers(vec![path_std_sync::Arc::new(RejectingStatusTool)]);
    let cid = ensure_test_user_agent(&mut h);
    let status = &mut h
        .agent_runtime
        .agent_registry
        .agents
        .get_mut(&cid)
        .expect("agent")
        .turn
        .work_status;
    for _ in 0..2 {
        status.record_substantive_tool_admission();
        assert!(!status.take_working_reminder());
    }
    status.record_substantive_tool_admission();

    h.finalize_cancelled_tool_turn(&cid);
    h.queue_working_reminder_if_needed(&cid);

    assert!(
        h.agent_runtime.agent_registry.agents[&cid]
            .dispatch
            .pending_prompts
            .is_empty()
    );
    h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("new work".into()))
        .expect("dispatch");
    h.handle_provider_response_finished(provider_tool_response(
        &read_nth_prompt_created(&h, 0),
        "after-cancel",
        "self_info",
        CborValue::Map(Vec::new()),
    ))
    .expect("run tool");
    assert_eq!(
        event_log_count(
            &h,
            |event| matches!(event, Event::AgentPromptSteered(p) if p.text == STATUS_REMINDER)
        ),
        0,
        "a cancelled substantive round does not leak an advisory"
    );
    h.shutdown().expect("shutdown");
}

/// An activating background-completion prompt remains subject to the ordinary
/// substantive-tool reminder policy.
#[test]
fn background_completion_substantive_tool_admission_records_working_reminder() {
    let td = TempDir::new().expect("tempdir");
    let mut h = echo_harness(td.path().join("state")).expect("start");
    h.install_internal_tool_handlers(vec![path_std_sync::Arc::new(RejectingStatusTool)]);
    let cid = ensure_test_user_agent(&mut h);
    connect_ready_configured_extension(
        &mut h,
        "work-tool",
        "work-tool",
        tau_proto::ClientKind::Tool,
    );
    let connection = crate::test_connection_id("work-tool");
    h.tool_routing
        .registry
        .register(&connection, shared_test_tool_spec("do_work"));
    h.dispatch_prompt_for_agent(
        &cid,
        PendingPrompt::activating_background_completion("background work ready".to_owned()),
    )
    .expect("dispatch activating background completion");
    for round in 0..3 {
        let prompt = read_nth_prompt_created(&h, round);
        let call_id = format!("background-work-{round}");
        h.handle_provider_response_finished(provider_tool_response(
            &prompt,
            &call_id,
            "do_work",
            CborValue::Map(Vec::new()),
        ))
        .expect("run extension work");
        h.handle_extension_event_inner(
            &connection,
            Event::ToolResultReported(final_tool_result(&call_id, "do_work", "finished")),
        )
        .expect("finish extension work");
        assert_eq!(
            event_log_count(
                &h,
                |event| matches!(event, Event::AgentPromptSteered(p) if p.text == STATUS_REMINDER)
            ),
            usize::from(round == 2),
        );
    }
    h.shutdown().expect("shutdown");
}
/// Self metadata uses the exact prompt-owned model parameters rather than
/// mutable role selection and exposes the initial unreported status explicitly.
#[test]
fn self_info_uses_prompt_authority_and_current_runtime_status() {
    let td = TempDir::new().expect("tempdir");
    let state = td.path().join("state");
    let mut h = echo_harness(&state).expect("start");
    let expected_extensions = h.self_extension_info();
    assert!(!expected_extensions.is_empty());
    let recorded = path_std_sync::Arc::new(RecordingSelfInfoTool(path_std_sync::Mutex::new(None)));
    h.install_internal_tool_handlers(vec![recorded.clone()]);
    let cid = ensure_test_user_agent(&mut h);
    let role_name = h.role_name_for_agent_id(&cid);
    let role = h
        .config
        .available_roles
        .get_mut(&role_name)
        .expect("selected role");
    role.inference_compaction = Some(path_tau_config_settings::RoleCompaction::Disabled);
    role.compactions.insert(
        "post-response".to_owned(),
        path_tau_config_settings::CompactionPolicy {
            threshold: path_tau_config_settings::CompactionPolicyThreshold::Tokens(750),
            enable: true,
            when: path_tau_config_settings::ContextPolicyWhen {
                idle: None,
                at: path_tau_config_settings::ContextPolicyPoint::AfterResponse,
                statuses: Some(vec![tau_proto::AgentWorkStatusPhase::Working]),
            },
        },
    );
    h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("inspect self".to_owned()))
        .expect("dispatch prompt");
    let prompt = read_nth_prompt_created(&h, 0);

    let mut response = provider_tool_response(
        &prompt,
        "self-info-call",
        "record_self_info",
        CborValue::Map(Vec::new()),
    );
    response.usage = Some(tau_proto::ProviderTokenUsage {
        model: Some(prompt.model.clone()),
        prompt_sent_tokens: 250,
        prompt_cached_tokens: 50,
        prompt_cache_read_ceiling_tokens: None,
        cache: None,
        response_received_tokens: 10,
    });
    h.handle_provider_response_finished(response)
        .expect("run self-info call");

    let info = recorded
        .0
        .lock()
        .expect("self-info recorder")
        .clone()
        .expect("recorded metadata");
    assert_eq!(info.agent_id, prompt.agent_id);
    assert_eq!(info.extensions, expected_extensions);
    assert_eq!(info.session_id, prompt.session_id);
    assert_eq!(info.model, prompt.model);
    assert_eq!(info.effort, prompt.model_params.effort);
    assert_eq!(
        info.context.input_tokens,
        Some(tau_proto::TokenCount::new(250))
    );
    assert_eq!(
        info.context.cached_tokens,
        Some(tau_proto::TokenCount::new(50))
    );
    assert_eq!(
        info.context.input_token_limit,
        Some(tau_proto::TokenCount::new(128_000))
    );
    assert_eq!(
        info.context.context_window,
        Some(tau_proto::TokenCount::new(128_000))
    );
    assert_eq!(info.compaction.inference, None);
    assert!(!info.compaction.overflow);
    let post_response = info
        .compaction
        .named
        .iter()
        .find(|policy| policy.name == "post-response")
        .expect("custom policy");
    assert_eq!(
        post_response.threshold,
        Some(tau_proto::TokenCount::new(750))
    );
    // A configured numeric policy remains enabled independently of native
    // capability; the provider owns its standalone implementation.
    assert_eq!(post_response.state, "enabled");
    assert_eq!(info.provider_quota, None);
    assert_eq!(
        info.session_dir,
        Some(tau_config::settings::sessions_dir_of(&state).join(prompt.session_id.as_str()))
    );
    assert_eq!(
        info.work_status.phase(),
        tau_proto::AgentWorkStatusPhase::Unreported
    );
    assert_eq!(info.work_status.title(), None);
    h.shutdown().expect("shutdown");
}

/// The production response handler challenges a Working final once, then
/// accepts the next final without repeating an unanswered reminder.
#[test]
fn working_final_gate_uses_bounded_escape() {
    let td = TempDir::new().expect("tempdir");
    let sp = td.path().join("state");
    let mut h = echo_harness(&sp).expect("start");
    let cid = ensure_test_user_agent(&mut h);
    h.report_agent_work_status(
        &cid,
        crate::WorkStatusReport::new(
            tau_proto::AgentWorkStatusPhase::Working,
            "finish gate".to_owned(),
        )
        .expect("valid work status report"),
    )
    .expect("working");
    let watcher_cid = h.create_durable_user_agent(
        h.session_runtime.current_session_id.clone(),
        &h.config.selected_role.clone(),
    );
    let agent_id = durable_agent_id_for_conversation(&h, &cid);
    let watcher_id = durable_agent_id_for_conversation(&h, &watcher_cid);
    finish_test_agent_context_wait(&mut h, &watcher_id);
    h.set_agent_watch(
        watcher_id.as_str(),
        agent_id.as_str(),
        true,
        tau_proto::AgentWatchUpdateCause::AgentWatchEnable,
    );

    h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("finish gate".to_owned()))
        .expect("dispatch production user prompt");
    let outer_generation = h.agent_runtime.agent_registry.agents[&cid]
        .turn
        .turn_generation;
    {
        let prompt_id = match &h.agent_runtime.agent_registry.agents[&cid].turn.turn_state {
            AgentTurnState::AgentThinking { agent_prompt_id } => agent_prompt_id.clone(),
            state => panic!("candidate lacks an active prompt: {state:?}"),
        };
        h.handle_provider_response_finished(provider_text_response(
            &prompt_id,
            agent_id.clone(),
            "candidate",
        ))
        .expect("finish candidate");
        assert!(
            session_agent_message_received_events(&h)
                .iter()
                .all(|message| {
                    message.kind != tau_proto::AgentMessageKind::WatchResponse
                        || message.sender_id != agent_id
                        || message.recipient_id != watcher_id
                }),
            "Working candidate must not reach its watcher"
        );
        assert!(matches!(
            h.agent_runtime.agent_registry.agents[&cid].turn.turn_state,
            AgentTurnState::AgentThinking { .. }
        ));
        assert!(
            !h.agent_runtime.agent_registry.agents[&cid]
                .turn
                .terminal_notice_eligible,
            "challenged final must not arm an outer-finish notice"
        );
    }
    let final_prompt_id = match &h.agent_runtime.agent_registry.agents[&cid].turn.turn_state {
        AgentTurnState::AgentThinking { agent_prompt_id } => agent_prompt_id.clone(),
        state => panic!("escape continuation lacks an active prompt: {state:?}"),
    };
    assert!(
        !h.agent_runtime.agent_registry.agents[&cid]
            .turn
            .lifecycle_notification_only_turn,
        "Working challenge continuation remains an ordinary outer turn"
    );
    h.handle_provider_response_finished(provider_text_response(
        &final_prompt_id,
        agent_id.clone(),
        "accepted by bounded escape",
    ))
    .expect("finish through bounded escape");
    let agent = h
        .agent_runtime
        .agent_registry
        .agents
        .get(&cid)
        .expect("agent");
    assert_eq!(
        agent.turn.work_status.phase(),
        tau_proto::AgentWorkStatusPhase::Unknown
    );
    let watch_responses = session_agent_message_received_events(&h)
        .into_iter()
        .filter(|message| {
            message.kind == tau_proto::AgentMessageKind::WatchResponse
                && message.sender_id == agent_id
                && message.recipient_id == watcher_id
        })
        .collect::<Vec<_>>();
    assert_eq!(
        watch_responses.len(),
        1,
        "the bounded escape releases exactly one later final response to the watcher"
    );
    assert_eq!(
        watch_responses[0].message.body(),
        "accepted by bounded escape",
        "challenged candidate text must remain permanently withheld"
    );
    assert_eq!(agent.turn.turn_generation, outer_generation);
    assert!(matches!(agent.turn.turn_state, AgentTurnState::Idle));
    assert_eq!(
        event_log_events(&h)
            .iter()
            .filter(|event| matches!(event, Event::ProviderResponseFinished(_)))
            .count(),
        2
    );
    h.shutdown().expect("shutdown");
}

/// An Unreported agent with a status-capable prompt can answer immediately,
/// even after a rejected status call caused a second inference.
#[test]
fn unreported_final_without_substantive_work_finishes_unchallenged() {
    for rejected_status in [false, true] {
        let td = TempDir::new().expect("tempdir");
        let mut h = echo_harness(td.path().join("state")).expect("start");
        h.install_internal_tool_handlers(vec![std::sync::Arc::new(RejectingStatusTool)]);
        let cid = ensure_test_user_agent(&mut h);
        h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("say hello".to_owned()))
            .expect("dispatch status-capable prompt");
        let initial = read_nth_prompt_created(&h, 0);
        let prompt = if rejected_status {
            h.handle_provider_response_finished(provider_tool_response(
                &initial,
                "rejected-status",
                "status",
                CborValue::Map(Vec::new()),
            ))
            .expect("handle status-only response");
            assert_eq!(
                event_log_count(&h, |event| matches!(
                    event,
                    Event::ToolStarted(started) if started.call_id.as_str() == "rejected-status"
                )),
                1
            );
            read_nth_prompt_created(&h, 1)
        } else {
            initial
        };
        assert!(
            h.prompt_coordination
                .prompt_runtime
                .trailer_prompts
                .status
                .contains(&prompt.agent_prompt_id),
        );
        let prompt_id = prompt.agent_prompt_id;
        h.handle_provider_response_finished(provider_text_response(
            &prompt_id,
            prompt.agent_id,
            "hello",
        ))
        .expect("accept final");
        assert_eq!(
            event_log_count(&h, |event| matches!(
                event,
                Event::ProviderResponseFinished(response)
                    if response.agent_prompt_id == prompt_id
                        && response.final_status_disposition == tau_proto::FinalStatusDisposition::Accepted
            )),
            1
        );
        assert_eq!(
            event_log_count(&h, |event| matches!(
                event,
                Event::AgentOuterTurnFinished(_)
            )),
            1
        );
        assert_eq!(
            h.agent_runtime.agent_registry.agents[&cid]
                .turn
                .work_status
                .phase(),
            tau_proto::AgentWorkStatusPhase::Unreported
        );
        h.shutdown().expect("shutdown");
    }
}

/// A tool result followed by an unreported final finishes the turn without a
/// third provider prompt, even when the prompt exposed the status trailer.
#[test]
fn unreported_final_after_tool_work_finishes_unchallenged() {
    let td = TempDir::new().expect("tempdir");
    let mut h = echo_harness(td.path().join("state")).expect("start");
    enable_test_role_tools(&mut h, &["self_info"]);
    h.install_internal_tool_handlers(vec![std::sync::Arc::new(RejectingStatusTool)]);
    let cid = ensure_test_user_agent(&mut h);
    let agent_id = durable_agent_id_for_conversation(&h, &cid);

    h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("report status".to_owned()))
        .expect("dispatch status-capable prompt");
    h.handle_provider_response_finished(provider_tool_response(
        &read_nth_prompt_created(&h, 0),
        "substantive-self-info",
        "self_info",
        CborValue::Map(Vec::new()),
    ))
    .expect("handle substantive tool response");
    let candidate_prompt_id = match &h.agent_runtime.agent_registry.agents[&cid].turn.turn_state {
        AgentTurnState::AgentThinking { agent_prompt_id } => agent_prompt_id.clone(),
        state => panic!("candidate lacks an active prompt: {state:?}"),
    };
    assert!(
        h.prompt_coordination
            .prompt_runtime
            .trailer_prompts
            .status
            .contains(&candidate_prompt_id)
    );
    h.handle_provider_response_finished(provider_text_response(
        &candidate_prompt_id,
        agent_id,
        "oak",
    ))
    .expect("accept unreported final");
    assert_eq!(
        event_log_count(&h, |event| matches!(event, Event::AgentPromptCreated(_))),
        2
    );
    assert_eq!(
        event_log_count(&h, |event| matches!(
            event,
            Event::ProviderResponseFinished(response)
                if response.agent_prompt_id == candidate_prompt_id
                    && response.final_status_disposition == tau_proto::FinalStatusDisposition::Accepted
        )),
        1
    );
    assert_eq!(
        event_log_count(&h, |event| matches!(
            event,
            Event::AgentOuterTurnFinished(_)
        )),
        1
    );

    assert!(matches!(
        h.agent_runtime.agent_registry.agents[&cid].turn.turn_state,
        AgentTurnState::Idle
    ));
    assert_eq!(
        h.agent_runtime.agent_registry.agents[&cid]
            .turn
            .work_status
            .phase(),
        tau_proto::AgentWorkStatusPhase::Unreported
    );
    assert!(
        !h.prompt_coordination
            .prompt_runtime
            .tool_specs
            .contains_key(&candidate_prompt_id),
        "every completed no-tool prompt must release its frozen tool surface"
    );

    h.shutdown().expect("shutdown status-capable harness");

    let mut statusless_h =
        echo_harness(td.path().join("statusless-state")).expect("start status-less harness");
    let statusless_cid = ensure_test_user_agent(&mut statusless_h);
    let statusless_id = durable_agent_id_for_conversation(&statusless_h, &statusless_cid);
    statusless_h
        .dispatch_prompt_for_agent(
            &statusless_cid,
            PendingPrompt::user("finish without status tool".to_owned()),
        )
        .expect("dispatch status-less prompt");
    statusless_h
        .handle_provider_response_finished(provider_tool_response(
            &read_nth_prompt_created(&statusless_h, 0),
            "statusless-self-info",
            "self_info",
            CborValue::Map(Vec::new()),
        ))
        .expect("handle substantive tool response");
    let statusless_prompt_id = match &statusless_h.agent_runtime.agent_registry.agents
        [&statusless_cid]
        .turn
        .turn_state
    {
        AgentTurnState::AgentThinking { agent_prompt_id } => agent_prompt_id.clone(),
        state => panic!("status-less prompt is not active: {state:?}"),
    };
    assert!(
        !statusless_h
            .prompt_coordination
            .prompt_runtime
            .trailer_prompts
            .status
            .contains(&statusless_prompt_id),
        "the immutable dispatched prompt surface must not expose status"
    );
    statusless_h
        .handle_provider_response_finished(provider_text_response(
            &statusless_prompt_id,
            statusless_id,
            "status-less final",
        ))
        .expect("accept status-less final");
    assert!(matches!(
        statusless_h.agent_runtime.agent_registry.agents[&statusless_cid]
            .turn
            .turn_state,
        AgentTurnState::Idle
    ));
    statusless_h.install_internal_tool_handlers(vec![std::sync::Arc::new(RejectingStatusTool)]);
    statusless_h
        .dispatch_prompt_for_agent(
            &statusless_cid,
            PendingPrompt::user("now say hello".to_owned()),
        )
        .expect("dispatch a new status-capable outer turn");
    let next = read_nth_prompt_created(&statusless_h, 2);
    assert!(
        statusless_h
            .prompt_coordination
            .prompt_runtime
            .trailer_prompts
            .status
            .contains(&next.agent_prompt_id),
    );
    statusless_h
        .handle_provider_response_finished(provider_text_response(
            &next.agent_prompt_id,
            next.agent_id,
            "hello",
        ))
        .expect("accept final without carrying over substantive work from the preceding turn");
    assert_eq!(
        event_log_count(&statusless_h, |event| matches!(
            event,
            Event::AgentOuterTurnFinished(_)
        )),
        2
    );
    statusless_h
        .shutdown()
        .expect("shutdown status-less harness");
}

/// The challenged Working final projects neither a delegated result nor
/// detachment; the next unanswered final releases the result and
/// detaches the child.
#[test]
fn delegated_working_final_projects_after_bounded_escape() {
    let td = TempDir::new().expect("tempdir");
    let mut h = echo_harness(td.path().join("state")).expect("start");
    h.config.selected_model = Some("test/model".into());
    let frames = connect_test_tool(&mut h, "conn-working-final");
    let parent_cid = ensure_test_user_agent(&mut h);
    h.tool_routing
        .tool_runtime
        .tool_agents
        .insert("parent-agent-start".into(), parent_cid);
    h.handle_start_agent_request(
        &crate::test_connection_id("conn-working-final"),
        StartAgentRequest {
            trusted_internal_spans: Vec::new(),
            parent_agent: None,
            query_id: "q-working-final".to_owned(),
            instruction: "Perform delegated work.".to_owned(),
            role: None,
            input_stats: tau_proto::ToolUseStats::default(),
            tool_call_id: Some("parent-agent-start".into()),
            task_name: None,
        },
    )
    .expect("start delegated agent");
    let child_cid = ext_query_cid(&h, "q-working-final").expect("delegated child");
    let child_agent_id = durable_agent_id_for_conversation(&h, &child_cid);
    h.report_agent_work_status(
        &child_cid,
        crate::WorkStatusReport::new(
            tau_proto::AgentWorkStatusPhase::Working,
            "delegated final".to_owned(),
        )
        .expect("valid Working report"),
    )
    .expect("accept Working");
    let originator = tau_proto::PromptOriginator::Extension {
        name: crate::test_extension_name("conn-working-final"),
        query_id: "q-working-final".to_owned(),
    };

    {
        let prompt_id = h
            .prompt_coordination
            .prompt_runtime
            .agents
            .iter()
            .find_map(|(prompt_id, prompt_cid)| {
                (prompt_cid == &child_cid).then(|| prompt_id.clone())
            })
            .expect("delegated prompt");
        let mut response = provider_text_response(&prompt_id, child_agent_id.clone(), "candidate");
        response.originator = originator.clone();
        h.handle_provider_response_finished(response)
            .expect("challenge delegated Working final");
        assert!(matches!(
            h.agent_runtime.agent_registry.agents[&child_cid]
                .turn
                .turn_state,
            AgentTurnState::AgentThinking { .. }
        ));
        assert!(
            h.agent_runtime.agent_registry.agents[&child_cid]
                .identity
                .parent_tool_call_id
                .is_some()
        );
        assert!(frames.lock().expect("frames").iter().all(|routed| {
            !matches!(
                peel_inner_event(&routed.frame),
                Some(Event::StartAgentResult(result)) if result.query_id == "q-working-final"
            )
        }));
    }

    let final_prompt_id = h
        .prompt_coordination
        .prompt_runtime
        .agents
        .iter()
        .find_map(|(prompt_id, prompt_cid)| (prompt_cid == &child_cid).then(|| prompt_id.clone()))
        .expect("post-Done delegated prompt");
    let mut response =
        provider_text_response(&final_prompt_id, child_agent_id.clone(), "delegated answer");
    response.originator = originator;
    h.handle_provider_response_finished(response)
        .expect("finish delegated work after Done");

    let results = frames
        .lock()
        .expect("frames")
        .iter()
        .filter_map(|routed| match peel_inner_event(&routed.frame) {
            Some(Event::StartAgentResult(result)) if result.query_id == "q-working-final" => {
                Some(result.clone())
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].text, "delegated answer");
    let child = &h.agent_runtime.agent_registry.agents[&child_cid];
    assert!(child.identity.parent_tool_call_id.is_none());
    assert!(child.identity.parent_agent_id.is_none());
    assert!(matches!(child.turn.turn_state, AgentTurnState::Idle));
    assert_eq!(
        child.turn.work_status.phase(),
        tau_proto::AgentWorkStatusPhase::Unknown
    );
    assert!(
        h.agent_runtime
            .agent_registry
            .session_loaded
            .contains(&child_agent_id)
    );
    h.shutdown().expect("shutdown");
}

/// An external Working worker stays unavailable until an accepted budget
/// escape, including response-only and continuation crash cuts.
#[test]
fn delegated_final_status_cold_cuts_working_external() {
    assert_delegated_final_status_cold_cuts(true, false);
}

/// A harness-owned Working worker retains delegated recovery until an accepted
/// budget escape, without replaying a prior dispatch or requester result.
#[test]
fn delegated_final_status_cold_cuts_working_harness() {
    assert_delegated_final_status_cold_cuts(true, true);
}

/// Status-visible Unreported external workers complete on the first final.
#[test]
fn delegated_final_status_cold_cuts_unreported_external() {
    assert_delegated_final_status_cold_cuts(false, false);
}

/// Status-visible Unreported harness workers complete on the first final
/// without restoring status or transient request authority.
#[test]
fn delegated_final_status_cold_cuts_unreported_harness() {
    assert_delegated_final_status_cold_cuts(false, true);
}

/// Exercise exact journal prefixes and two cold boots per cut.
fn assert_delegated_final_status_cold_cuts(working: bool, harness_owned: bool) {
    let td = TempDir::new().expect("tempdir");
    let state = td.path().join("state");
    let mut h = echo_harness(&state).expect("start");
    enable_test_role_tools(&mut h, &["self_info"]);
    h.config.selected_model = Some("test/model".into());
    h.install_internal_tool_handlers(vec![std::sync::Arc::new(RejectingStatusTool)]);
    let source = if harness_owned {
        HARNESS_CONNECTION_ID
    } else {
        "cold-final-provider-client"
    };
    if !harness_owned {
        connect_test_tool(&mut h, source);
    }
    let parent = ensure_test_user_agent(&mut h);
    h.tool_routing
        .tool_runtime
        .tool_agents
        .insert("cold-final-call".into(), parent);
    let mut query = ext_query("cold-final-query");
    query.tool_call_id = Some("cold-final-call".into());
    h.handle_start_agent_request(&crate::test_connection_id(source), query)
        .expect("start parented worker");
    let cid = ext_query_cid(&h, "cold-final-query").expect("worker");
    let agent_id = durable_agent_id_for_conversation(&h, &cid);
    let originator = h.agent_runtime.agent_registry.agents[&cid]
        .identity
        .originator
        .clone();
    if working {
        h.report_agent_work_status(
            &cid,
            crate::WorkStatusReport::new(
                tau_proto::AgentWorkStatusPhase::Working,
                "cold final".to_owned(),
            )
            .expect("valid Working report"),
        )
        .expect("accept Working");
    } else {
        // Exercise a status-capable final after substantive tool work.
        let initial = read_nth_prompt_created(&h, 0);
        h.prompt_coordination
            .prompt_runtime
            .trailer_prompts
            .status
            .remove(&initial.agent_prompt_id);
        let mut response = provider_tool_response(
            &initial,
            "cold-final-self-info",
            "self_info",
            CborValue::Map(Vec::new()),
        );
        response.originator = originator.clone();
        h.handle_provider_response_finished(response)
            .expect("handle substantive tool response");
    }
    for index in 0..(if working { 2 } else { 1 }) {
        let prompt_id = match &h.agent_runtime.agent_registry.agents[&cid].turn.turn_state {
            AgentTurnState::AgentThinking { agent_prompt_id } => agent_prompt_id.clone(),
            other => panic!("missing prompt {index}: {other:?}"),
        };
        assert!(
            h.prompt_coordination
                .prompt_runtime
                .trailer_prompts
                .status
                .contains(&prompt_id)
        );
        let mut response = provider_text_response(&prompt_id, agent_id.clone(), "candidate");
        response.originator = originator.clone();
        h.handle_provider_response_finished(response)
            .expect("handle worker terminal");
    }
    let records = h
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(agent_id.as_str())
        .expect("read worker journal");
    let terminals = records
        .iter()
        .enumerate()
        .filter_map(|(index, record)| {
            if let Event::ProviderResponseFinished(response) = &record.event {
                (response.stop_reason != tau_proto::ProviderStopReason::ToolCalls)
                    .then_some((index, response.final_status_disposition))
            } else {
                None
            }
        })
        .collect::<Vec<_>>();
    let mut cuts = Vec::new();
    if working {
        assert_eq!(terminals.len(), 2);
        let (first, disposition) = terminals[0];
        assert_eq!(disposition, tau_proto::FinalStatusDisposition::Challenged);
        let reminder = records
            .iter()
            .enumerate()
            .skip(first + 1)
            .find_map(|(i, record)| match &record.event {
                Event::AgentPromptSteered(prompt)
                    if prompt.text == WORKING_FINAL_STATUS_REMINDER =>
                {
                    Some(i)
                }
                _ => None,
            })
            .expect("challenge reminder");
        let checkpoint = records
            .iter()
            .enumerate()
            .skip(reminder + 1)
            .find_map(|(i, record)| {
                matches!(record.event, Event::AgentInferenceDispatchStarted(_)).then_some(i)
            })
            .expect("challenge continuation checkpoint");
        cuts.extend([
            (first + 1, false, false),
            (reminder + 1, false, harness_owned),
            (checkpoint + 1, false, harness_owned),
        ]);
    } else {
        assert_eq!(terminals.len(), 1);
        assert!(!records.iter().any(|record| matches!(
            &record.event,
            Event::AgentPromptSteered(prompt) if prompt.trusted_internal_spans.iter().any(
                |span| span.envelope == Some(tau_proto::SemanticEnvelope::StatusReminder)
            )
        )));
    }
    let (accepted, disposition) = *terminals.last().expect("accepted final");
    assert_eq!(disposition, tau_proto::FinalStatusDisposition::Accepted);
    cuts.extend([(accepted + 1, true, false), (records.len(), true, false)]);
    h.shutdown().expect("finish source boot");
    drop(h);
    for (cut, completed, resumes_reminder) in cuts {
        rewrite_agent_records(&state, &agent_id, &records[..cut]);
        for _resume_index in 0..2 {
            let captured = Arc::new(Mutex::new(None));
            let destination = captured.clone();
            let restored_id = agent_id.clone();
            let mut restored = echo_harness_with_start_reason_before_session_init(
                "s1",
                &state,
                tau_proto::SessionStartReason::Resume,
                Box::new(move |h| {
                    assert!(
                        !h.session_runtime
                            .agent_store
                            .agent_history_is_evicted(&restored_id)
                    );
                    *destination.lock().expect("capture") =
                        Some(h.restored_agent_runtime_from_log(restored_id.as_str()));
                }),
            )
            .expect("cold resume exact cut");
            let runtime = captured
                .lock()
                .expect("capture")
                .take()
                .expect("startup fold");
            assert_eq!(runtime.originator.is_user(), completed, "cut={cut}");
            assert_eq!(runtime.parent_agent.is_none(), completed, "cut={cut}");
            assert_eq!(runtime.resumable, completed || harness_owned, "cut={cut}");
            if !completed {
                assert_eq!(runtime.originator, originator);
            }
            if let Some(route) = restored
                .agent_runtime
                .agent_registry
                .agent_routes
                .get(&agent_id)
            {
                let worker = &restored.agent_runtime.agent_registry.agents[route];
                assert_eq!(
                    worker.turn.work_status.phase(),
                    tau_proto::AgentWorkStatusPhase::Unreported
                );
            }
            let events = event_log_events(&restored);
            let new_prompts = events
                .iter()
                .filter_map(|event| match event {
                    Event::AgentPromptCreated(prompt) if prompt.agent_id == agent_id => {
                        Some(prompt)
                    }
                    _ => None,
                })
                .collect::<Vec<_>>();
            // The durable reminder owns one new activation only when
            // its successor checkpoint had not survived.
            assert_eq!(new_prompts.len(), usize::from(resumes_reminder));
            for prompt in new_prompts {
                assert!(!records[..cut].iter().any(|record| matches!(
                    &record.event,
                    Event::AgentInferenceDispatchStarted(checkpoint)
                        if checkpoint.agent_prompt_id == prompt.agent_prompt_id
                )));
            }
            let unexpected = events
                .iter()
                .filter(|event| match event {
                    Event::StartAgentRequest(request) => request.query_id == "cold-final-query",
                    Event::StartAgentResult(result) => result.query_id == "cold-final-query",
                    _ => false,
                })
                .collect::<Vec<_>>();
            assert!(
                unexpected.is_empty(),
                "cold recovery must not recreate worker requests, results, or provider work: cut={cut}, harness={harness_owned}, events={unexpected:?}"
            );
            restored.shutdown().expect("finish restored boot");
        }
    }
}

/// The production response handler makes an unsuccessful terminal Unknown
/// exactly once without scheduling a Working continuation.
#[test]
fn unsuccessful_working_terminal_bypasses_reminders() {
    let td = TempDir::new().expect("tempdir");
    let sp = td.path().join("state");
    let mut h = echo_harness(&sp).expect("start");
    let cid = ensure_test_user_agent(&mut h);
    h.report_agent_work_status(
        &cid,
        crate::WorkStatusReport::new(
            tau_proto::AgentWorkStatusPhase::Working,
            "failing".to_owned(),
        )
        .expect("valid work status report"),
    )
    .expect("working");
    let prompt_id = test_agent_prompt_id("status-error");
    seed_agent_thinking(&mut h, &cid, prompt_id.as_str());
    h.prompt_coordination
        .prompt_runtime
        .agents
        .insert(prompt_id.clone(), cid.clone());
    let response = ProviderResponseFinished {
        dispatch_to_first_semantic_us: None,
        compaction_input_bytes: None,
        error_category: None,
        automatic_compaction_decision: None,
        output_length_disposition: tau_proto::OutputLengthDisposition::None,
        estimated_api_cost_rates: None,
        estimated_api_cost_increment: None,
        agent_prompt_id: prompt_id,
        agent_id: durable_agent_id_for_conversation(&h, &cid),
        output_items: Vec::new(),
        stop_reason: tau_proto::ProviderStopReason::Error,
        error: Some("provider failed".to_owned()),
        failure_kind: Some(tau_proto::ProviderFailureKind::Unknown),
        context_limit_telemetry: None,
        interrupted_retry: false,
        accepted_trailer_text: Vec::new(),
        full_tool_call_displays: Vec::new(),
        streamed_tool_items: Vec::new(),
        final_status_disposition: tau_proto::FinalStatusDisposition::Accepted,
        recovery_disposition: tau_proto::ContextRecoveryDisposition::None,
        usage: None,
        originator: tau_proto::PromptOriginator::User,
        compaction_original_input_tokens: None,
        compaction_output_tokens: None,
        backend: None,
        provider_attempt: Default::default(),
        provider_response_id: None,
        ws_pool_delta: None,
    };
    h.handle_provider_response_finished(response)
        .expect("finish unsuccessful terminal");
    assert_eq!(
        h.agent_runtime.agent_registry.agents[&cid]
            .turn
            .work_status
            .phase(),
        tau_proto::AgentWorkStatusPhase::Unknown
    );
    assert!(
        h.agent_runtime.agent_registry.agents[&cid]
            .dispatch
            .pending_prompts
            .is_empty()
    );
    h.shutdown().expect("shutdown");
}

/// Repeated synthetic dispatch terminalization invalidates Working once and
/// never installs a final-response reminder.
#[test]
fn synthetic_dispatch_terminal_emits_one_unknown_without_reminder() {
    let td = TempDir::new().expect("tempdir");
    let sp = td.path().join("state");
    let mut h = echo_harness(&sp).expect("start");
    let cid = ensure_test_user_agent(&mut h);
    let watched_id = durable_agent_id_for_conversation(&h, &cid);
    let watcher_cid = h.create_durable_user_agent(
        h.session_runtime.current_session_id.clone(),
        &h.config.selected_role.clone(),
    );
    let watcher_id = durable_agent_id_for_conversation(&h, &watcher_cid);
    h.set_agent_watch(
        watcher_id.as_str(),
        watched_id.as_str(),
        true,
        tau_proto::AgentWatchUpdateCause::AgentWatchEnable,
    );
    h.report_agent_work_status(
        &cid,
        crate::WorkStatusReport::new(
            tau_proto::AgentWorkStatusPhase::Working,
            "synthetic failure".to_owned(),
        )
        .expect("valid work status report"),
    )
    .expect("working");
    h.agent_runtime
        .agent_registry
        .agents
        .get_mut(&cid)
        .expect("agent")
        .dispatch
        .activation_dispatch = path_crate_agent::ActivationDispatchState::DispatchUncertain {
        owner: path_crate_agent::InferenceCheckpointOwner::Inference,
        agent_prompt_id: test_agent_prompt_id("synthetic-terminal"),
        through: tau_proto::AgentHead::Root,
        dispatch: crate::agent::InferenceDispatchOwnership {
            model: "test/model".into(),
            operation: tau_proto::PromptOperation::Inference,
            activation_cut: tau_proto::AgentHead::Root,
        },
    };
    h.terminalize_owned_dispatch_error(&cid, "route failed".to_owned());
    h.terminalize_owned_dispatch_error(&cid, "duplicate route failure".to_owned());

    let unknowns = session_agent_message_received_events(&h)
        .into_iter()
        .filter(|message| {
            message.kind == tau_proto::AgentMessageKind::WatchWorkStatus
                && message.watch_work_status.as_ref().is_some_and(|status| {
                    !status.initial
                        && status.work_status.phase() == tau_proto::AgentWorkStatusPhase::Unknown
                })
        })
        .count();
    assert_eq!(unknowns, 1);
    assert!(
        h.agent_runtime.agent_registry.agents[&cid]
            .dispatch
            .pending_prompts
            .is_empty()
    );
    h.shutdown().expect("shutdown");
}

/// Settling substantive work while nonworking queues one reminder, while an
/// accepted Working report suppresses it.
#[test]
fn foreground_settlement_follows_current_working_status() {
    for working in [false, true] {
        let td = TempDir::new().expect("tempdir");
        let sp = td.path().join("state");
        let mut h = echo_harness(&sp).expect("start");
        let cid = ensure_test_user_agent(&mut h);
        if working {
            h.report_agent_work_status(
                &cid,
                crate::WorkStatusReport::new(
                    tau_proto::AgentWorkStatusPhase::Working,
                    "already working".to_owned(),
                )
                .expect("valid Working report"),
            )
            .expect("accept Working");
        }
        for _ in 0..3 {
            h.agent_runtime
                .agent_registry
                .agents
                .get_mut(&cid)
                .expect("agent")
                .turn
                .work_status
                .record_substantive_tool_admission();
            h.queue_working_reminder_if_needed(&cid);
        }
        assert_eq!(
            h.agent_runtime.agent_registry.agents[&cid]
                .dispatch
                .pending_prompts
                .iter()
                .filter(|prompt| prompt.text == STATUS_REMINDER)
                .count(),
            usize::from(!working)
        );
        h.shutdown().expect("shutdown");
    }
}

/// The intrinsic production handler derives nondurable storage, model context
/// and compaction state, unavailable quota, current status, and ready extension
/// builds before publishing its line-oriented tool result.
#[test]
fn self_info_production_dispatch_reports_memory_only_current_status() {
    let td = TempDir::new().expect("tempdir");
    let mut h = echo_harness_memory_only(td.path().join("state")).expect("start memory-only");
    enable_test_role_tools(&mut h, &["self_info"]);
    let cid = ensure_test_user_agent(&mut h);
    h.report_agent_work_status(
        &cid,
        crate::WorkStatusReport::new(
            tau_proto::AgentWorkStatusPhase::Working,
            "Inspect runtime identity".to_owned(),
        )
        .expect("status"),
    )
    .expect("report status");
    h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("inspect self".to_owned()))
        .expect("dispatch prompt");
    let prompt = read_nth_prompt_created(&h, 0);
    h.handle_provider_response_finished(provider_tool_response(
        &prompt,
        "production-self-info-call",
        "self_info",
        CborValue::Map(Vec::new()),
    ))
    .expect("run intrinsic self-info");

    let result = event_log_events(&h)
        .into_iter()
        .find_map(|event| match event {
            Event::ToolResult(result) if result.call_id.as_str() == "production-self-info-call" => {
                result.result.as_text().map(ToOwned::to_owned)
            }
            _ => None,
        })
        .expect("intrinsic self-info result");
    let (extension_rows, headers): (Vec<_>, Vec<_>) = result
        .lines()
        .partition(|line| line.starts_with("extension: "));
    assert_eq!(
        headers.join("\n"),
        format!(
            "agent_id: {}\nsession_id: s1\nsession_dir: (none)\ntau: {}\nmodel: {}\neffort_requested: {}\neffort_effective: {}\nstatus: working\nstatus_task_name: Inspect runtime identity",
            prompt.agent_id,
            crate::self_info_tool::tau_version_label(),
            prompt.model.model,
            prompt.model_params.effort.requested,
            prompt.model_params.effort.effective
        )
    );
    let extensions = h.self_extension_info();
    assert!(!extensions.is_empty());
    assert_eq!(extension_rows.len(), extensions.len());
    for (row, extension) in extension_rows.iter().zip(extensions) {
        let (release, revision) = extension
            .build_identity
            .as_ref()
            .map(|identity| {
                (
                    identity.release.as_str(),
                    identity.revision.as_deref().unwrap_or("unknown"),
                )
            })
            .unwrap_or(("unknown", "unknown"));
        assert_eq!(
            *row,
            format!(
                "extension: {} instance={} restart={} release={release} build={revision}",
                extension.name, extension.instance_id, extension.restart_attempt,
            )
        );
    }
    h.shutdown().expect("shutdown");
}

/// Frozen status availability selects explicit phases, while a settled
/// no-status turn infers Done and an accepted unresolved Working final becomes
/// Unknown.
#[test]
fn outer_finish_policy_status_matrix_is_closed_and_policy_only() {
    use tau_proto::AgentWorkStatusPhase::{Blocked, Done, Unknown, Unreported, Waiting, Working};

    assert_eq!(
        Harness::finalizing_outer_turn_policy_status(false, Working, false),
        Done
    );
    for phase in [Done, Waiting, Blocked, Unknown, Unreported] {
        assert_eq!(
            Harness::finalizing_outer_turn_policy_status(true, phase, false),
            phase
        );
    }
    assert_eq!(
        Harness::finalizing_outer_turn_policy_status(true, Working, false),
        Unknown
    );
    assert_eq!(
        Harness::finalizing_outer_turn_policy_status(true, Working, true),
        Working
    );
}

/// Work-status reports and invalidations publish complete live and replay stats
/// snapshots, preserving the last canonical title when Working becomes Unknown.
#[test]
fn agent_stats_snapshots_publish_work_status_transitions_and_replay() {
    let td = TempDir::new().expect("tempdir");
    let sp = td.path().join("state");
    let mut h = echo_harness(&sp).expect("start");
    let live = connect_test_tool(&mut h, "work-status-live");
    h.complete_subscription(
        &crate::test_connection_id("work-status-live"),
        Vec::new(),
        vec![EventSelector::Exact(
            tau_proto::EventName::AGENT_STATS_UPDATED,
        )],
    )
    .expect("subscribe");
    drain_stats_updated(&live);
    let cid = ensure_test_user_agent(&mut h);
    let public_id = durable_agent_id_for_conversation(&h, &cid);
    drain_stats_updated(&live);

    h.report_agent_work_status(
        &cid,
        crate::WorkStatusReport::new(
            tau_proto::AgentWorkStatusPhase::Working,
            "publish lifecycle".to_owned(),
        )
        .expect("valid working report"),
    )
    .expect("publish working status");
    let working = drain_stats_updated(&live);
    assert!(working.iter().any(|snapshot| {
        snapshot.agent_id == public_id
            && snapshot.work_status.phase() == tau_proto::AgentWorkStatusPhase::Working
            && snapshot.work_status.title() == Some("publish lifecycle")
    }));

    assert!(
        h.agent_runtime
            .agent_registry
            .agents
            .get_mut(&cid)
            .expect("loaded agent")
            .turn
            .work_status
            .invalidate_working(),
        "working state must invalidate"
    );
    h.notify_work_status_transition(&cid);
    let unknown = drain_stats_updated(&live);
    assert!(unknown.iter().any(|snapshot| {
        snapshot.agent_id == public_id
            && snapshot.work_status.phase() == tau_proto::AgentWorkStatusPhase::Unknown
            && snapshot.work_status.title() == Some("publish lifecycle")
    }));

    let replay = connect_test_tool(&mut h, "work-status-replay");
    h.complete_subscription(
        &crate::test_connection_id("work-status-replay"),
        vec![EventSelector::Exact(
            tau_proto::EventName::AGENT_STATS_UPDATED,
        )],
        Vec::new(),
    )
    .expect("subscribe for replay");
    drive_harness_until_history_complete(&mut h);
    let replayed = drain_stats_updated(&replay);
    assert!(replayed.iter().any(|snapshot| {
        snapshot.agent_id == public_id
            && snapshot.work_status.phase() == tau_proto::AgentWorkStatusPhase::Unknown
            && snapshot.work_status.title() == Some("publish lifecycle")
    }));
    h.shutdown().expect("shutdown");
}

/// session is removed.
#[test]
fn agent_watch_provider_status_fanout_dedupes_and_cleans_up() {
    let td = TempDir::new().expect("tempdir");
    let sp = td.path().join("state");
    let mut h = echo_harness(&sp).expect("start");
    let watched_cid = ensure_test_user_agent(&mut h);
    let watcher_cid = h.create_durable_user_agent(
        h.session_runtime.current_session_id.clone(),
        &h.config.selected_role.clone(),
    );
    let late_cid = h.create_durable_user_agent(
        h.session_runtime.current_session_id.clone(),
        &h.config.selected_role.clone(),
    );
    let watched_id = durable_agent_id_for_conversation(&h, &watched_cid).to_string();
    let watcher_id = durable_agent_id_for_conversation(&h, &watcher_cid).to_string();
    let late_id = durable_agent_id_for_conversation(&h, &late_cid).to_string();
    for cid in [&watcher_cid, &late_cid] {
        h.agent_runtime
            .agent_registry
            .agents
            .get_mut(cid)
            .expect("watcher")
            .turn
            .turn_state = AgentTurnState::AgentThinking {
            agent_prompt_id: test_agent_prompt_id(format!("busy-{cid}")),
        };
    }
    h.set_agent_watch(
        &watcher_id,
        &watched_id,
        true,
        tau_proto::AgentWatchUpdateCause::AgentWatchEnable,
    );

    let session_id = h.session_runtime.current_session_id.clone();
    let status = |state| tau_proto::AgentWatchProviderStatusNotification {
        session_id: session_id.clone(),
        subscription_id: String::new(),
        turn_generation: tau_proto::AgentOuterTurnGeneration::from_raw(4),
        agent_prompt_id: test_agent_prompt_id("sp-provider-watch"),
        state,
        initial: false,
    };
    for attempt in 1..=50 {
        h.update_agent_watch_provider_status(
            &watched_id,
            status(tau_proto::AgentWatchProviderState::Retrying {
                category: tau_proto::AgentWatchProviderCategory::Transport,
                attempt,
                next_retry_delay_secs: attempt,
            }),
        );
    }
    h.update_agent_watch_provider_status(
        &watched_id,
        status(tau_proto::AgentWatchProviderState::Retrying {
            category: tau_proto::AgentWatchProviderCategory::Transport,
            attempt: 3,
            next_retry_delay_secs: 3,
        }),
    );
    assert!(matches!(
        h.agent_runtime.agent_watch.provider_status[&watched_id].state,
        tau_proto::AgentWatchProviderState::Retrying { attempt: 50, .. }
    ));
    h.update_agent_watch_provider_status(
        &watched_id,
        status(tau_proto::AgentWatchProviderState::Retrying {
            category: tau_proto::AgentWatchProviderCategory::Throttle,
            attempt: 51,
            next_retry_delay_secs: 60,
        }),
    );
    h.update_agent_watch_provider_status(
        &watched_id,
        status(tau_proto::AgentWatchProviderState::RecoveringContext { attempt: 51 }),
    );
    h.update_agent_watch_provider_status(
        &watched_id,
        status(tau_proto::AgentWatchProviderState::TerminalError {
            failure_kind: tau_proto::ProviderFailureKind::ContextWindowExceeded,
            attempt: 51,
        }),
    );

    let watcher_statuses: Vec<_> = session_agent_message_received_events(&h)
        .into_iter()
        .filter(|message| {
            message.kind == tau_proto::AgentMessageKind::WatchProviderStatus
                && message.recipient_id.as_str() == watcher_id
        })
        .collect();
    assert_eq!(watcher_statuses.len(), 4);
    assert!(matches!(
        watcher_statuses[0]
            .watch_provider_status
            .as_ref()
            .expect("retry status")
            .state,
        tau_proto::AgentWatchProviderState::Retrying {
            category: tau_proto::AgentWatchProviderCategory::Transport,
            attempt: 6,
            ..
        }
    ));
    assert!(matches!(
        h.agent_runtime.agent_watch.provider_status[&watched_id].state,
        tau_proto::AgentWatchProviderState::TerminalError { attempt: 51, .. }
    ));
    assert!(
        watcher_statuses
            .iter()
            .all(|message| !message.message.body().contains("secret-provider-body")),
        "only closed categories may cross the watch boundary"
    );

    h.set_agent_watch(
        &late_id,
        &watched_id,
        true,
        tau_proto::AgentWatchUpdateCause::AgentWatchEnable,
    );
    let late = session_agent_message_received_events(&h)
        .into_iter()
        .rev()
        .find(|message| {
            message.kind == tau_proto::AgentMessageKind::WatchProviderStatus
                && message.recipient_id.as_str() == late_id
        })
        .expect("late status snapshot");
    let late_status = late.watch_provider_status.expect("late typed status");
    assert!(late_status.initial);
    assert!(matches!(
        late_status.state,
        tau_proto::AgentWatchProviderState::TerminalError { attempt: 51, .. }
    ));
    assert!(
        h.agent_runtime
            .agent_registry
            .agents
            .get(&late_cid)
            .expect("late watcher")
            .dispatch
            .pending_prompts
            .is_empty(),
        "initial snapshots are client-visible but never model prompts"
    );
    assert_eq!(
        h.agent_watch_provider_status_summary(&watched_id)
            .as_deref(),
        Some(
            "provider operation ended with an error (context_window_exceeded); this does not establish that the agent stopped"
        )
    );
    h.set_agent_watch(
        &late_id,
        &watched_id,
        true,
        tau_proto::AgentWatchUpdateCause::AgentWatchEnable,
    );
    let reenabled_initials = session_agent_message_received_events(&h)
        .iter()
        .filter(|message| {
            message.recipient_id.as_str() == late_id
                && message
                    .watch_provider_status
                    .as_ref()
                    .is_some_and(|status| status.initial)
        })
        .count();
    assert_eq!(reenabled_initials, 2);
    assert!(
        h.agent_runtime.agent_registry.agents[&late_cid]
            .dispatch
            .pending_prompts
            .is_empty()
    );

    h.set_agent_watch(
        &watcher_id,
        &watched_id,
        false,
        tau_proto::AgentWatchUpdateCause::AgentWatchDisable,
    );
    assert!(
        h.agent_runtime
            .agent_watch
            .provider_deliveries
            .keys()
            .all(|subscription_id| {
                h.agent_runtime
                    .agent_watch
                    .subscriptions
                    .values()
                    .any(|active| active == subscription_id)
            }),
        "disable must remove only the retired subscription's dedupe keys"
    );
    let before = session_agent_message_received_events(&h).len();
    h.update_agent_watch_provider_status(
        &watched_id,
        status(tau_proto::AgentWatchProviderState::Blocked {
            category: tau_proto::AgentWatchProviderCategory::Compaction,
        }),
    );
    let after_disable = session_agent_message_received_events(&h);
    assert_eq!(
        after_disable
            .iter()
            .skip(before)
            .filter(|message| message.recipient_id.as_str() == watcher_id)
            .count(),
        0
    );
    h.prune_agent_watch(&late_id, &watched_id);
    assert!(h.watchers_for_agent(&watched_id).is_empty());
    assert!(
        h.agent_runtime.agent_watch.provider_deliveries.is_empty(),
        "pruning the final relation drops its delivery bucket"
    );
    h.shutdown().expect("shutdown");
}
