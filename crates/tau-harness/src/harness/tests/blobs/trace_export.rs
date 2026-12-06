use super::*;

/// The same journal survives a move. Historical project roots authorize only
/// their own occurrences, even when the target is no longer loaded anywhere.
#[test]
fn trace_export_scopes_moved_journal_before_blob_publication() {
    for (local, glob, success) in [
        (true, None, true),
        (false, None, false),
        (false, Some("/unrelated/*"), false),
        (false, Some("/work/*"), true),
    ] {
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
                    review_recipient: None,
                    message: tau_proto::ContextMessage::builder(text),
                }),
            );
        }
        drop(store);
        let mut h = quiet_provider_harness(td.path()).expect("harness");
        if let Some(glob) = glob {
            h.config
                .accepted_harness_settings
                .agent_history
                .trace_export
                .allow_project_roots = vec![
                tau_config::inter_session_policy::ProjectRootGlob::new(glob.into())
                    .expect("absolute root glob"),
            ];
        }
        let sink = connect_activated_blob_extension(&mut h);
        let cid = ensure_test_user_agent(&mut h);
        h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("inspect".into()))
            .expect("dispatch export prompt");
        let prompt = read_nth_prompt_created(&h, 0);
        let call_id = "export-attempt".to_owned();
        h.handle_provider_response_finished(dispatch::provider_tool_response(
            &prompt,
            &call_id,
            crate::trace_export::NAME,
            CborValue::Map(vec![
                ("agent_id".into(), target.as_str().into()),
                ("format".into(), "agent-tools-jsonl".into()),
            ]),
        ))
        .expect("run trace tool");
        let deadline = Instant::now() + Duration::from_secs(10);
        let result = loop {
            if let Some(result) = event_log_events(&h).into_iter().find_map(|e| match e {
                Event::ToolResult(v) if v.call_id.as_str() == call_id => Some(Some(v.result)),
                Event::ToolError(v) if v.call_id.as_str() == call_id => Some(None),
                _ => None,
            }) {
                break result;
            }
            assert!(Instant::now() < deadline, "missing trace completion");
            if let Ok(HarnessEvent::Command(cmd)) =
                h.runtime_io.rx.recv_timeout(Duration::from_millis(20))
            {
                h.handle_harness_command(cmd)
                    .expect("handle worker completion");
            }
        };
        assert_eq!(result.is_some(), success);
        if let Some(result) = result {
            let result: serde_json::Value =
                result.deserialized().expect("structured trace receipt");
            assert_eq!(result["truncated"], false);
            let key = result["blob"]
                .as_str()
                .expect("bare blob key")
                .parse()
                .expect("validated blob key");
            let (_, data) =
                identity::download(&mut h, &sink, &key).expect("download ordinary blob");
            let text = String::from_utf8(data).expect("UTF-8 JSONL");
            assert!(text.contains("allowed-message"));
            assert!(!text.contains("private-message"));
            if !local {
                // C can trace B's project, not A's. B's receipt must not turn
                // this into a second route to A's bytes through the shared CAS.
                let project = h.session_runtime.project_root.clone();
                h.shutdown().expect("flush exporting harness");
                drop(h);
                let third = tau_config::settings::AgentTraceExportPolicy {
                    allow_project_roots: vec![
                        tau_config::inter_session_policy::ProjectRootGlob::new(
                            project.to_str().expect("fixture path").into(),
                        )
                        .expect("exact B project"),
                    ],
                };
                let c = "third".parse().expect("session C");
                assert!(
                    tau_session_inspect::scoped_agent_trace(
                        &agents,
                        &target,
                        &c,
                        &third,
                        tau_session_inspect::ScopedTraceFormat::Tools,
                        usize::MAX
                    )
                    .is_err()
                );
                let trace = tau_session_inspect::scoped_agent_trace(
                    &agents,
                    &prompt.agent_id,
                    &c,
                    &third,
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
}
