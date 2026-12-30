//! Directory lock loss across cold recovery and live delegate cleanup.
use super::*;

pub(super) fn boot_locking_shell(state: &Path, reason: tau_proto::SessionStartReason) -> Harness {
    quiet_provider_with_tools(
        "s1",
        state,
        reason,
        crate::HarnessStorageMode::Durable,
        Some(Box::new(|h| {
            // Enable memory locks in this private in-process shell fixture.
            let shell = h
                .extensions
                .entries
                .values()
                .find(|e| e.name.as_str() == "shell")
                .expect("configured shell");
            h.runtime_io
                .bus
                .send_to(
                    &shell.connection_id,
                    None,
                    tau_proto::HarnessOutputMessage::Configure(tau_proto::Configure {
                        instance_name: shell.name.clone(),
                        purpose: tau_proto::ConfigurePurpose::Runtime,
                        harness_protocol_version: Some(tau_proto::PROTOCOL_VERSION),
                        config: tau_proto::json_to_cbor(
                            &serde_json::json!({"dir_lock":{"enable":true}}),
                        ),
                        blob_limits: Default::default(),
                        tool_prefix: None,
                        state_dir: None,
                        secrets: Default::default(),
                        absent_optional_secrets: Default::default(),
                        settings_files: Default::default(),
                    }),
                )
                .expect("enable test locking");
            for role in h.config.available_roles.values_mut() {
                role.enable_tools
                    .extend([ToolName::new("dir_lock"), ToolName::new("shell")]);
            }
        })),
        vec![crate::harness::InProcessTool {
            name: "shell",
            tool_prefix: None,
            runner: |r, w, root| {
                tau_ext_shell::run_for_test_harness(r, w, root).map_err(|e| e.to_string())
            },
        }],
    )
    .expect("boot real shell and quiet provider")
}

pub(super) fn pump_until(h: &mut Harness, mut done: impl FnMut(&Harness) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !done(h) {
        let event = h
            .recv_event_until(deadline)
            .expect("expected recovery progress");
        h.handle_runtime_event(event, &mut 0)
            .expect("handle runtime ingress");
    }
}

fn grant_project_lock(h: &mut Harness) -> AgentPromptCreated {
    let cid = h.create_durable_user_agent(
        h.session_runtime.current_session_id.clone(),
        &h.config.selected_role.clone(),
    );
    pump_until(h, |h| h.agent_context_ready_for(&cid));
    h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("check the project".to_owned()))
        .expect("start user prompt");
    let first = read_nth_prompt_created(h, 0);
    h.handle_provider_response_finished(provider_tool_response(
        &first,
        "manual-grant",
        "dir_lock",
        tau_proto::json_to_cbor(&serde_json::json!({"command":"update","directory":"."})),
    ))
    .expect("issue manual grant");
    pump_until(h, |h| {
        event_log_contains_any_source(
            h,
            |e| matches!(e,Event::ProviderToolResult(r) if r.call_id.as_str()=="manual-grant"),
        )
    });
    first
}

/// Tracked completion leaves the delegate loaded. Its prevented
/// edit must settle on the retained route, not wait for disconnection.
#[test]
fn delegate_return_settles_background_edit_waiting_on_parent_lock() {
    let td = TempDir::new().expect("private fixture root");
    let mut h = boot_locking_shell(td.path(), tau_proto::SessionStartReason::Initial);
    for role in h.config.available_roles.values_mut() {
        role.enable_tools.push(ToolName::new("replace"));
    }
    let first = grant_project_lock(&mut h);
    let parent = h.agent_runtime.agent_registry.agent_routes[&first.agent_id].clone();
    let mut query = ext_query("waiting-delegate");
    h.tool_routing
        .tool_runtime
        .tool_agents
        .insert("delegate-call".into(), parent);
    query.tool_call_id = Some("delegate-call".into());
    h.handle_start_agent_request(crate::harness::harness_connection_id(), query)
        .expect("start tracked delegate");
    let delegate = ext_query_cid(&h, "waiting-delegate").expect("delegate route");
    pump_until(&mut h, |h| {
        event_log_contains_any_source(
            h,
            |event| matches!(event, Event::AgentPromptCreated(p) if p.agent_id != first.agent_id),
        )
    });
    let prompt = read_nth_prompt_created(&h, 2);
    let fixture = td.path().join("test-project/fixture");
    std::fs::write(&fixture, "old").expect("seed edit target");
    let mut edit = provider_tool_response(
        &prompt,
        "waiting-edit",
        "edit",
        tau_proto::json_to_cbor(
            &serde_json::json!({"path":"fixture","edits":[{"oldText":"old","newText":"no"}]}),
        ),
    );
    edit.originator = prompt.originator.clone();
    h.handle_provider_response_finished(edit)
        .expect("issue edit");
    pump_until(&mut h, |h| {
        event_log_contains_any_source(h, |event| {
            matches!(event, Event::ToolProgress(p) if p.call_id.as_str()=="waiting-edit" &&
            p.display.as_ref().is_some_and(|d| d.status_text == "waiting"))
        })
    });
    h.process_background_deadlines_at(Instant::now() + Duration::from_secs(120));
    assert!(
        h.tool_routing
            .tool_runtime
            .tool_turn
            .is_backgrounded(&"waiting-edit".into())
    );
    let next = read_nth_prompt_created(&h, 3);
    let mut done = provider_text_response(&next.agent_prompt_id, next.agent_id.clone(), "done");
    done.originator = next.originator.clone();
    h.handle_provider_response_finished(done)
        .expect("return delegate");
    pump_until(&mut h, |h| {
        event_log_contains_any_source(
            h,
            |event| matches!(event, Event::ToolBackgroundError(e) if e.call_id.as_str()=="waiting-edit"),
        )
    });
    assert_eq!(
        h.tool_routing
            .tool_runtime
            .background_completion_targets
            .get("waiting-edit"),
        Some(&delegate)
    );
    assert!(
        !h.tool_routing
            .tool_runtime
            .tool_agents
            .contains_key("waiting-edit")
    );
    assert_eq!(
        event_log_count(
            &h,
            |e| matches!(e, Event::ToolCancelledReported(c) if c.call_id.as_str()=="waiting-edit")
        ),
        1
    );
    h.shutdown().expect("shutdown");
    assert_eq!(
        std::fs::read_to_string(fixture).expect("read target"),
        "old"
    );
}

/// Cut at a real foreground shell call, with or without a preceding clean
/// unlock.
fn resume_shell_round(state: &Path, released: bool) -> (Harness, AgentPromptCreated) {
    let mut h = boot_locking_shell(state, tau_proto::SessionStartReason::Initial);
    let first = grant_project_lock(&mut h);
    let mut next = read_nth_prompt_created(&h, 1);
    if released {
        h.handle_provider_response_finished(provider_tool_response(
            &next,
            "ordinary-release",
            "dir_lock",
            tau_proto::json_to_cbor(&serde_json::json!({"command":"unlock","directory":"."})),
        ))
        .expect("issue ordinary unlock");
        pump_until(&mut h, |h| {
            event_log_contains_any_source(
                h,
                |e| matches!(e, Event::ProviderToolResult(result) if result.call_id.as_str()=="ordinary-release"),
            )
        });
        next = read_nth_prompt_created(&h, 2);
    }
    h.handle_provider_response_finished(provider_tool_response(
        &next,
        "cut-shell",
        "shell",
        tau_proto::json_to_cbor(&serde_json::json!({"command":"true"})),
    ))
    .expect("issue bounded shell command");
    assert!(event_log_contains_any_source(
        &h,
        |e| matches!(e,Event::ToolStarted(t) if t.call_id.as_str()=="cut-shell")
    ));
    let cut = h
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(first.agent_id.as_str())
        .expect("snapshot crash cut")
        .to_vec();
    assert!(cut.iter().any(|r|matches!(&r.event,Event::AgentMetadataSet(m) if !m.inheritable && m.value==CborValue::Text(state.join("test-project").canonicalize().expect("canonical project").display().to_string()))));
    h.shutdown().expect("stop initial harness");
    drop(h);
    interrupted_inference::install_agent_crash_cut(state, first.agent_id.as_str(), &cut);
    let mut h = boot_locking_shell(state, tau_proto::SessionStartReason::Resume);
    pump_until(&mut h, |h| {
        event_log_contains_any_source(h, |e| matches!(e, Event::AgentPromptCreated(_)))
    });
    let recovery = read_nth_prompt_created(&h, 0);
    assert!(recovery.context.flatten_iter().any(|item| matches!(item,ContextItem::ToolResult(r) if r.call_id.as_str()=="cut-shell" && r.render_provider_text().contains("Side effects may have occurred"))));
    (h, recovery)
}

fn lock_warnings(recovery: &AgentPromptCreated) -> Vec<String> {
    recovery
        .context
        .flatten_iter()
        .filter_map(|item| match item {
            ContextItem::Message(message) if message.role == tau_proto::ContextRole::ToolData => {
                Some(message.content)
            }
            _ => None,
        })
        .flatten()
        .filter_map(|part| match part {
            tau_proto::ContentPart::Text { text }
                if text.contains("Your previous directory update lock") =>
            {
                Some(text)
            }
            _ => None,
        })
        .collect()
}

#[test]
fn ordinary_unlock_keeps_first_automatic_shell_repair_prompt_quiet() {
    let td = TempDir::new().expect("private fixture root");
    let (mut h, recovery) = resume_shell_round(td.path(), true);
    assert!(lock_warnings(&recovery).is_empty());
    assert!(!event_log_contains_any_source(&h, |e| matches!(
        e,
        Event::ExtPassiveContextAppendRequest(_)
    )));
    h.shutdown().expect("stop resumed harness");
}

#[test]
fn lost_lock_reaches_first_automatic_shell_repair_prompt() {
    let td = TempDir::new().expect("private fixture root");
    let state = td.path();
    let (mut h, recovery) = resume_shell_round(state, false);
    let warnings = lock_warnings(&recovery);
    assert_eq!(warnings.len(), 1);
    assert!(tau_proto::DIRECTORY_LOCK_LOST_PAYLOAD_ENVELOPE.matches_whole(&warnings[0]));
    assert!(warnings[0].contains(&state.join("test-project").display().to_string()));
    // A second restart after the append committed but before the shell received
    // its ACK must settle the original operation without another transcript
    // item.
    let mut ack_cut = h
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(recovery.agent_id.as_str())
        .expect("snapshot acknowledged append window")
        .to_vec();
    let end = ack_cut
        .iter()
        .position(|r| matches!(r.event, Event::AgentPassiveContextAppended(_)))
        .expect("committed passive context")
        + 1;
    ack_cut.truncate(end);
    h.shutdown().expect("stop before lost-ack cut");
    drop(h);
    interrupted_inference::install_agent_crash_cut(state, recovery.agent_id.as_str(), &ack_cut);
    let mut h = boot_locking_shell(state, tau_proto::SessionStartReason::Resume);
    pump_until(&mut h, |h| {
        event_log_contains_any_source(h, |e| matches!(e, Event::AgentMetadataUnset(_)))
    });
    let records = h
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(recovery.agent_id.as_str())
        .expect("replayed grant history");
    assert_eq!(
        records
            .iter()
            .filter(|r| matches!(r.event, Event::AgentPassiveContextAppended(_)))
            .count(),
        1
    );
    h.shutdown().expect("stop final harness");
}

#[test]
fn failed_delegate_sees_released_lock_on_same_loaded_followup() {
    let td = TempDir::new().expect("private fixture root");
    let mut h = boot_locking_shell(td.path(), tau_proto::SessionStartReason::Initial);
    let parent = ensure_test_user_agent(&mut h);
    let mut query = ext_query("lock-loss-delegate");
    let call_id = ToolCallId::new("delegate-call");
    h.tool_routing
        .tool_runtime
        .tool_agents
        .insert(call_id.clone(), parent);
    query.tool_call_id = Some(call_id);
    h.handle_start_agent_request(crate::harness::harness_connection_id(), query)
        .expect("start tracked delegate");
    let delegate = ext_query_cid(&h, "lock-loss-delegate").expect("delegate route");
    pump_until(&mut h, |h| {
        event_log_contains_any_source(h, |event| matches!(event, Event::AgentPromptCreated(_)))
    });
    let first = read_nth_prompt_created(&h, 0);
    let dir_args = |command| {
        tau_proto::json_to_cbor(&serde_json::json!({"command": command, "directory": "."}))
    };
    let mut grant =
        provider_tool_response(&first, "delegate-grant", "dir_lock", dir_args("update"));
    grant.originator = first.originator.clone();
    h.handle_provider_response_finished(grant)
        .expect("request manual grant");
    pump_until(&mut h, |h| {
        event_log_contains_any_source(h, |event| {
            matches!(
                event, Event::ProviderToolResult(result) if result.call_id.as_str() == "delegate-grant"
            )
        })
    });
    let after_grant = read_nth_prompt_created(&h, 1);
    let mut failed = provider_text_response(
        &after_grant.agent_prompt_id,
        after_grant.agent_id.clone(),
        "",
    );
    failed.originator = after_grant.originator.clone();
    failed.output_items.clear();
    failed.stop_reason = tau_proto::ProviderStopReason::Error;
    failed.error = Some("test provider error".to_owned());
    h.handle_provider_response_finished(failed)
        .expect("finish delegate with a provider error");
    assert!(event_log_contains_any_source(&h, |event| matches!(
        event, Event::StartAgentResult(result)
            if result.query_id == "lock-loss-delegate" && result.error.is_some()
    )));
    pump_until(&mut h, |h| {
        event_log_contains_any_source(h, |event| {
            matches!(
                event, Event::AgentPassiveContextAppended(appended)
                    if appended.agent_id == first.agent_id
                        && appended.kind == tau_proto::PassiveContextKind::DirectoryLockLost
                        && !appended.inference_activation
            )
        })
    });
    assert_eq!(
        h.agent_runtime
            .agent_registry
            .agent_routes
            .get(&first.agent_id),
        Some(&delegate)
    );
    assert!(
        !event_log_contains_any_source(&h, |event| matches!(
            event, Event::AgentPromptCreated(prompt)
                if prompt.agent_prompt_id != first.agent_prompt_id
                    && prompt.agent_prompt_id != after_grant.agent_prompt_id
        )),
        "the notice must not start a prompt"
    );

    h.dispatch_prompt_for_agent(&delegate, PendingPrompt::user("follow up".to_owned()))
        .expect("prompt the same loaded delegate");
    let followup = read_nth_prompt_created(&h, 2);
    assert_eq!(followup.agent_id, first.agent_id);
    let warnings = lock_warnings(&followup);
    assert_eq!(warnings.len(), 1);
    assert!(tau_proto::DIRECTORY_LOCK_LOST_PAYLOAD_ENVELOPE.matches_whole(&warnings[0]));
    assert!(warnings[0].contains(&td.path().join("test-project").display().to_string()));

    let mut unlock = provider_tool_response(
        &followup,
        "delegate-unlock-after-loss",
        "dir_lock",
        dir_args("unlock"),
    );
    unlock.originator = followup.originator.clone();
    h.handle_provider_response_finished(unlock)
        .expect("try to unlock the released directory");
    pump_until(&mut h, |h| {
        event_log_contains_any_source(h, |event| {
            matches!(
                event, Event::ProviderToolError(error)
                    if error.call_id.as_str() == "delegate-unlock-after-loss"
            )
        })
    });
    assert!(event_log_contains_any_source(&h, |event| {
        if let Event::ProviderToolError(error) = event
            && error.call_id.as_str() == "delegate-unlock-after-loss"
        {
            assert!(
                error.captured_output.as_ref().is_some_and(|output| {
                    output.text.contains("does not hold a directory lock")
                }),
                "{error:?}"
            );
            return true;
        }
        false
    }));
    h.shutdown().expect("stop harness");
}
