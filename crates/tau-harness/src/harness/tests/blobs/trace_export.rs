use tau_config::settings::AgentTraceExportPolicy;
use tau_proto::{ToolUseState, ToolUseStats, ToolUseStatus};

use super::*;

/// The same journal survives a move. Historical project roots authorize only
/// their own occurrences, even when the target is no longer loaded anywhere.
#[test]
fn trace_export_scopes_moved_journal_before_blob_publication() {
    use serde_json::json;
    let writer_grant = json!({"project_root": "/work/*", "allow_project_roots": ["/**"]});
    for (local, policy, success) in [
        (true, json!({"allow_project_roots": []}), true),
        (false, json!({}), false),
        (
            false,
            json!({"allow_project_roots": ["/unrelated/*"]}),
            false,
        ),
        (false, json!({"allow_project_roots": ["/work/*"]}), true),
        (false, json!({"by_writer": [writer_grant]}), true),
        (
            false,
            json!({"by_reader": [{"project_root": "/never-the-reader", "allow_project_roots": ["/work/*"]}]}),
            false,
        ),
        (
            false,
            json!({"by_writer": [writer_grant], "by_reader": [{"project_root": "/**", "allow_project_roots": []}]}),
            false,
        ),
        (
            false,
            json!({"by_reader": [{"project_root": "/**", "allow_project_roots": ["/work/*"]}], "by_writer": [{"project_root": "/work/*", "deny_project_roots": ["/**"]}]}),
            false,
        ),
    ] {
        trace_export_case(local, success, |_| policy);
    }
    trace_export_case(
        false,
        true,
        |startup| json!({"by_reader": [{"project_root": startup, "allow_project_roots": ["/work/*"]}]}),
    );
}

fn trace_export_case(local: bool, success: bool, policy: impl FnOnce(&Path) -> serde_json::Value) {
    let td = TempDir::new().expect("state");
    let target: AgentId = "finished-worker".parse().expect("target agent id");
    let agents = td.path().join("agents");
    let mut store = tau_core::AgentStore::open_fixture(&agents).expect("open target store");
    let mut append = |session: &str, root: &str, event| {
        store.bind_trace_origin(session.parse().expect("session id"), Path::new(root));
        store
            .append_agent_event(target.as_str(), None, event)
            .expect("append journal event");
    };
    append(
        "other",
        "/secret",
        Event::AgentStarted(tau_proto::AgentStarted {
            agent_id: target.clone(),
            creator: Some(tau_proto::AgentCreator::User),
            parent_agent: None,
            role: "worker".into(),
            display_name: None,
            metadata: vec![],
            ephemeral: false,
        }),
    );
    for (session, root, text) in [
        ("other", "/secret", "private-message"),
        (
            if local { "s1" } else { "other" },
            "/work/allowed",
            "allowed-message",
        ),
    ] {
        append(
            session,
            root,
            Event::AgentMessageSent(tau_proto::AgentMessageSent {
                message_id: text.parse().expect("message id"),
                sender_id: target.clone(),
                recipient: tau_proto::AgentMessageRecipient::Agent {
                    agent_id: "peer".parse().expect("peer id"),
                },
                kind: Default::default(),
                sender_notice: None,
                peer_address: None,
                review_recipient: None,
                message: tau_proto::ContextMessage::builder(text),
            }),
        );
    }
    drop(store);
    let config = td.path().join("config");
    std::fs::create_dir_all(&config).expect("config directory");
    let startup = td
        .path()
        .canonicalize()
        .expect("canonical fixture root")
        .join("test-project");
    let policy = policy(&startup);
    std::fs::write(
        config.join("harness.yaml"),
        format!("agent_trace_export: {policy}\n"),
    )
    .expect("configure trace reader");
    crate::retention_cleanup::finish_next_cleanup_during_startup();
    let mut h = quiet_provider_harness(td.path()).expect("harness");
    enable_test_role_tools(&mut h, &["agent_trace_export", "agent_trace_summary"]);
    let sink = connect_activated_blob_extension(&mut h);
    let cid = ensure_test_user_agent(&mut h);
    h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("inspect".into()))
        .expect("dispatch export prompt");
    let prompt = read_nth_prompt_created(&h, 0);
    // Hold an active read until the local export encounters a Busy
    // Finalize. The same worker must still be able to service Close.
    let mut blocker = local.then(|| {
        let key = identity::upload(&mut h, &sink, "file", "text/plain", vec![1]).key;
        let BlobValue::Opened { read, .. } =
            rpc(&mut h, &sink, BlobOp::Open { key }).expect("open")
        else {
            panic!("expected a reader")
        };
        read
    });
    let call_id = "export-attempt".to_owned();
    h.handle_provider_response_finished(dispatch::provider_tool_response(
        &prompt,
        &call_id,
        crate::trace_export::NAME,
        CborValue::Map(vec![
            ("agent_id".into(), format!("@{target}").into()),
            ("format".into(), "agent-tools-jsonl".into()),
        ]),
    ))
    .expect("run trace tool");
    let progress = event_log_events(&h)
        .into_iter()
        .find_map(|e| match e {
            Event::ToolProgress(p) if p.call_id.as_str() == call_id => p.display,
            _ => None,
        })
        .expect("pending export row");
    let assert_identity = |display: &ToolUseState| {
        assert_eq!(display.args, target.as_str());
        assert_eq!(display.mode, "tools");
        assert!(display.parent_call_id.is_none());
        assert!(display.payload.is_none());
    };
    assert_identity(&progress);
    assert_eq!(progress.status, ToolUseStatus::InProgress);
    assert!(progress.stats.is_empty());
    let deadline = Instant::now() + Duration::from_secs(10);
    let result = loop {
        if let Some(result) = event_log_events(&h).into_iter().find_map(|e| match e {
            Event::ToolResult(v) if v.call_id.as_str() == call_id => {
                let display = v.display.expect("export receipt row");
                assert_identity(&display);
                assert_eq!(display.status, ToolUseStatus::Success);
                Some(Some((v.result, display)))
            }
            Event::ToolError(v) if v.call_id.as_str() == call_id => {
                let display = v.display.expect("unavailable trace row");
                assert_identity(&display);
                assert_eq!(display.status, ToolUseStatus::Error);
                assert!(display.status_text.is_empty());
                assert!(display.stats.is_empty());
                Some(None)
            }
            _ => None,
        }) {
            break result;
        }
        assert!(Instant::now() < deadline, "missing trace completion");
        if let Ok(HarnessEvent::Command(cmd)) =
            h.runtime_io.rx.recv_timeout(Duration::from_millis(20))
        {
            if matches!(cmd, crate::event::HarnessCommand::RetryTrace(_))
                && let Some(read) = blocker.take()
            {
                assert_eq!(
                    rpc(&mut h, &sink, BlobOp::Close { read }),
                    Ok(BlobValue::Done)
                );
            }
            h.handle_harness_command(cmd)
                .expect("handle worker completion");
        }
    };
    assert!(blocker.is_none(), "local export did not retry");
    assert_eq!(result.is_some(), success);
    if let Some((result, display)) = result {
        let result: serde_json::Value = result.deserialized().expect("structured trace receipt");
        assert_eq!(result["truncated"], false);
        assert_eq!(display.stats.bytes, result["bytes"].as_u64());
        let [records] = display.progress_counters.as_slice() else {
            panic!("one export record counter");
        };
        assert_eq!(records.label.as_deref(), Some("records"));
        assert_eq!(records.complete, result["selected_records"].as_u64());
        assert!(display.info_chips.is_empty());
        let key = result["blob"]
            .as_str()
            .expect("bare blob key")
            .parse()
            .expect("validated blob key");
        let (_, data) = identity::download(&mut h, &sink, &key).expect("download ordinary blob");
        let text = String::from_utf8(data).expect("UTF-8 JSONL");
        assert!(text.contains("allowed-message"));
        assert!(!text.contains("private-message"));
        if !local {
            let p = read_nth_prompt_created(&h, 1);
            let qualified = format!("other/{target}");
            h.handle_provider_response_finished(dispatch::provider_tool_response(
                &p,
                "remote-summary",
                crate::trace_export::SUMMARY,
                CborValue::Map(vec![("agent_id".into(), format!("other/@{target}").into())]),
            ))
            .expect("request an authorized summary from another session");
            let (log, display) = await_trace_summary(&mut h, "remote-summary");
            assert_eq!(log, "No authorized outer-turn boundaries recorded.");
            assert_eq!(display.status, ToolUseStatus::Success);
            assert_eq!(display.args, qualified);
            assert_eq!(display.mode, "agent only");

            // C can trace B's project, not A's. B's receipt must not turn
            // this into a second route to A's bytes through the shared CAS.
            let project = h.session_runtime.project_root.clone();
            h.shutdown().expect("flush exporting harness");
            drop(h);
            let third = AgentTraceExportPolicy {
                allow_project_roots: Some(vec![
                    tau_config::inter_session_policy::ProjectRootGlob::new(
                        project.to_str().expect("fixture path").into(),
                    )
                    .expect("exact B project"),
                ]),
                ..Default::default()
            };
            let c = "third".parse().expect("session C");
            assert!(
                tau_session_inspect::scoped_agent_trace(
                    &agents,
                    &target,
                    &c,
                    third.for_reader(Path::new("/third")),
                    tau_session_inspect::ScopedTraceFormat::Tools,
                    usize::MAX
                )
                .is_err()
            );
            let trace = tau_session_inspect::scoped_agent_trace(
                &agents,
                &prompt.agent_id,
                &c,
                third.for_reader(Path::new("/third")),
                tau_session_inspect::ScopedTraceFormat::Tools,
                usize::MAX,
            )
            .expect("C can trace B");
            let text = String::from_utf8(trace.bytes).expect("C trace JSONL");
            assert!(text.contains(crate::trace_export::NAME));
            assert!(!text.contains(&key.to_string()));
        }
    }
}

fn await_trace_summary(h: &mut Harness, call_id: &str) -> (String, ToolUseState) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(result) = event_log_events(h).into_iter().find_map(|e| match e {
            Event::ToolResult(v) if v.call_id.as_str() == call_id => Some(v),
            Event::ToolError(v) if v.call_id.as_str() == call_id => panic!("{v:?}"),
            _ => None,
        }) {
            return (
                result.result.deserialized::<String>().expect("direct log"),
                result.display.expect("complete summary row"),
            );
        }
        assert!(Instant::now() < deadline, "missing summary");
        if let Ok(HarnessEvent::Command(cmd)) =
            h.runtime_io.rx.recv_timeout(Duration::from_millis(20))
        {
            h.handle_harness_command(cmd).expect("worker completion");
        }
    }
}

/// A model receives a direct log of its previous turn, including both prompts
/// of a tool continuation but only the accepted status control, not prose.
#[test]
fn trace_summary_returns_outer_turns_directly() {
    let td = TempDir::new().expect("state");
    let mut h = quiet_provider_harness(td.path()).expect("harness");
    enable_test_role_tools(&mut h, &["self_info"]);
    h.config
        .available_roles
        .get_mut(&h.config.selected_role)
        .expect("role")
        .enable_tool_groups
        .push(tau_proto::ToolGroupName::new("agent_tracing"));
    h.install_internal_tool_handlers(vec![Arc::new(dispatch::RejectingStatusTool)]);
    let cid = ensure_test_user_agent(&mut h);
    h.dispatch_prompt_for_agent(&cid, PendingPrompt::human_ui("fixture input".into()))
        .expect("dispatch");
    let p = read_nth_prompt_created(&h, 0);
    let mut first =
        dispatch::provider_tool_response(&p, "inspect-self", "self_info", CborValue::Map(vec![]));
    first.usage = Some(tau_proto::ProviderTokenUsage {
        prompt_sent_tokens: 2400,
        ..Default::default()
    });
    h.handle_provider_response_finished(first)
        .expect("tool response");
    let p = read_nth_prompt_created(&h, 1);
    let mut end = dispatch::provider_text_response(
        &p.agent_prompt_id,
        p.agent_id.clone(),
        "Private prose\ntau-sta",
    );
    let tau_proto::ContextItem::Message(msg) = &mut end.output_items[0] else {
        panic!("assistant message")
    };
    msg.content
        .push(tau_proto::ContentPart::CitationMetadataInvalid);
    msg.content.push(tau_proto::ContentPart::Text {
        text: "tus: done - Checks passed".into(),
    });
    end.usage = Some(tau_proto::ProviderTokenUsage {
        prompt_sent_tokens: 3200,
        ..Default::default()
    });
    h.handle_provider_response_finished(end)
        .expect("end response");
    h.dispatch_prompt_for_agent(&cid, PendingPrompt::human_ui("inspect timeline".into()))
        .expect("dispatch summary prompt");
    let p = read_nth_prompt_created(&h, 2);
    assert_eq!(
        h.session_runtime
            .persistence_owner
            .as_ref()
            .expect("durable harness")
            .wait_for_latest_durability_for_test(Duration::from_secs(5)),
        tau_core::DurabilityBarrierOutcome::Durable
    );
    h.handle_provider_response_finished(dispatch::provider_tool_response(
        &p,
        "summary",
        crate::trace_export::SUMMARY,
        CborValue::Map(vec![(
            "agent_id".into(),
            format!("{}/@{}", p.session_id, p.agent_id).into(),
        )]),
    ))
    .expect("summary request");
    let (log, display) = await_trace_summary(&mut h, "summary");

    assert!(log.contains("; wake: user; ctx: 2400\n"), "{log}");
    assert!(
        log.contains("status: done - Checks passed; ctx: 3200; tools: 1; turns: 2"),
        "{log}"
    );
    assert!(!log.contains("Private prose"));
    assert_eq!(display.args, format!("{}/{}", p.session_id, p.agent_id));
    assert_eq!(display.mode, "with descendants");
    assert_eq!(display.stats, ToolUseStats::for_text(&log));
    assert!(display.payload.is_none());
    assert_eq!(
        h.session_runtime
            .persistence_owner
            .as_ref()
            .expect("durable harness")
            .wait_for_latest_durability_for_test(Duration::from_secs(5)),
        tau_core::DurabilityBarrierOutcome::Durable
    );
    let journal = h
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(p.agent_id.as_str())
        .expect("summary journal");
    assert!(journal.iter().any(|entry| matches!(
        &entry.event,
        Event::ProviderToolResult(result)
            if result.call_id.as_str() == "summary" && result.display.as_ref() == Some(&display)
    )));
    assert!(!journal.iter().any(|entry| matches!(
        &entry.event, Event::ToolProgress(progress) if progress.call_id.as_str() == "summary"
    )));
    let exported = tau_session_inspect::scoped_agent_trace(
        h.session_runtime.agent_store.agents_dir(),
        &p.agent_id,
        &p.session_id,
        AgentTraceExportPolicy::default().for_reader(&h.session_runtime.project_root),
        tau_session_inspect::ScopedTraceFormat::Tools,
        usize::MAX,
    )
    .expect("tools export");
    let text = String::from_utf8(exported.bytes).expect("jsonl");
    assert!(text.contains(crate::trace_export::SUMMARY));
    assert!(!text.contains("wake: user; ctx: 2400"));

    let role = h.role_name_for_agent_id(&cid);
    let policy = h.config.available_roles.get_mut(&role).expect("role");
    policy
        .disable_tools
        .push(ToolName::new(crate::trace_export::NAME));
    policy
        .enable_tools
        .push(ToolName::new(crate::trace_export::SUMMARY));
    let specs = h.gather_effective_tool_specs_for_role_model(&role, Some(&p.model));
    assert!(
        !specs
            .iter()
            .any(|tool| tool.name.as_str() == crate::trace_export::SUMMARY)
    );
}
