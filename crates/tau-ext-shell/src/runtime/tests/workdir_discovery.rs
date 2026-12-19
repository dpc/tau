//! Workdir discovery uses explicit agent state and acknowledges installed
//! scans.

use super::*;

/// Extract one declared replacement from already-emitted protocol frames.
fn take_snapshot(
    rx: &mpsc::Receiver<HarnessInputMessage>,
) -> tau_proto::ExtensionAgentDiscoverySnapshotDeclared {
    std::iter::from_fn(|| rx.try_recv().ok())
        .find_map(|message| match message {
            HarnessInputMessage::Emit(emit) => match *emit.event {
                Event::ExtensionAgentDiscoverySnapshotDeclared(snapshot) => Some(snapshot),
                _ => None,
            },
            _ => None,
        })
        .expect("discovery snapshot")
}

/// Restored and inherited metadata both select the agent's project instead of
/// the shell process startup directory; subsequent scans use the committed
/// value.
#[test]
fn workdir_discovery_scans_explicit_initial_and_committed_paths() {
    for replayed in [false, true] {
        let tmp = tempfile::TempDir::new().expect("tempdir");
        let first = tmp.path().join("first");
        let second = tmp.path().join("second");
        for (path, text) in [(&first, "first-project"), (&second, "second-project")] {
            std::fs::create_dir(path).expect("project");
            std::fs::write(path.join("AGENTS.md"), text).expect("instructions");
        }
        let (tx, rx) = mpsc::channel();
        let mut runtime = ShellRuntime::new(
            Output::channel(tx),
            ExtConfig::default(),
            DiscoverySourcePolicy::Environment,
        );
        runtime.catalog_support = true;
        let agent_id = tau_proto::AgentId::parse("project-agent").expect("agent");
        let session_id = tau_proto::SessionId::parse("project-session").expect("session");
        let initialization_id =
            tau_proto::AgentInitializationId::parse("project-load").expect("load");
        runtime
            .handle_event(
                Event::AgentMetadataSet(tau_proto::AgentMetadataSet {
                    agent_id: agent_id.clone(),
                    key: runtime.cwd_state.key(),
                    value: CborValue::Text(first.display().to_string()),
                    mutation_id: None,
                    inheritable: true,
                }),
                replayed,
            )
            .expect("remember cwd");
        while rx.try_recv().is_ok() {}
        runtime
            .handle_event(
                Event::SessionAgentLoaded(tau_proto::SessionAgentLoaded {
                    main: false,
                    session_id: session_id.clone(),
                    agent_id: agent_id.clone(),
                    agent_initialization_id: initialization_id.clone(),
                    ephemeral: false,
                }),
                false,
            )
            .expect("load");
        runtime
            .handle_agent_replay_complete(tau_proto::AgentReplayComplete {
                timer_presets_pending: false,
                agent_id: agent_id.clone(),
                session_id: Some(session_id.clone()),
                error: None,
            })
            .expect("replay boundary");
        let initial = take_snapshot(&rx);
        assert!(initial.workdir_binding.is_some());
        assert!(
            initial
                .catalog
                .as_ref()
                .expect("catalog")
                .instructions
                .iter()
                .any(|file| file.content == "first-project")
        );
        assert!(
            !initial
                .catalog
                .as_ref()
                .expect("catalog")
                .instructions
                .iter()
                .any(|file| file.content == "second-project")
        );
        while rx.try_recv().is_ok() {}

        // Deliberately leave the local cwd fold at `first`: the harness request
        // owns the actual committed scan value even when delivery is reordered.
        let request = tau_proto::HarnessAgentDiscoveryRefreshRequested {
            full_refresh: false,
            session_id,
            agent_id: agent_id.clone(),
            agent_initialization_id: initialization_id,
            metadata_key: runtime.cwd_state.key(),
            metadata_value: Some(CborValue::Text(second.display().to_string())),
            refresh_id: 7,
            retained_user_state: vec![],
        };
        runtime
            .handle_discovery_refresh(request.clone())
            .expect("refresh");
        let refreshed = take_snapshot(&rx);
        assert_eq!(refreshed.refresh_id, Some(7));
        assert!(refreshed.workdir_binding.is_none());
        assert!(
            refreshed
                .catalog
                .as_ref()
                .expect("catalog")
                .instructions
                .iter()
                .any(|file| file.content == "second-project")
        );
        assert!(
            !refreshed
                .catalog
                .as_ref()
                .expect("catalog")
                .instructions
                .iter()
                .any(|file| file.content == "first-project")
        );

        std::fs::remove_file(second.join("AGENTS.md")).expect("delete instructions");
        runtime
            .handle_discovery_refresh(request.clone())
            .expect("duplicate request");
        assert!(rx.try_recv().is_err());
        let mut request = request;
        request.refresh_id += 1;
        runtime
            .handle_discovery_refresh(request.clone())
            .expect("same path rescan");
        assert!(
            !take_snapshot(&rx)
                .catalog
                .as_ref()
                .expect("catalog")
                .instructions
                .iter()
                .any(|file| file.content == "second-project")
        );
        std::fs::remove_dir(&second).expect("remove cwd");
        request.refresh_id += 1;
        runtime
            .handle_discovery_refresh(request)
            .expect("unavailable cwd");
        let failed = take_snapshot(&rx);
        assert!(failed.discovery_error.is_some());
        assert!(failed.catalog.is_none());
    }
}

/// A loaded setter remains reserved after metadata echo and cancellation until
/// its matching durable discovery ACK; duplicate ACKs never duplicate
/// terminals.
#[test]
fn workdir_discovery_setter_waits_for_installed_ack_even_when_cancelled() {
    for (cancel, committed, later) in [
        (false, "/tmp", Some("/later")),
        (false, "/tmp", None),
        (true, "/tmp", Some("/later")),
        (false, "/rewritten", Some("/tmp")),
    ] {
        let (tx, rx) = mpsc::channel();
        let mut runtime = ShellRuntime::new(
            Output::channel(tx),
            ExtConfig::default(),
            DiscoverySourcePolicy::Environment,
        );
        let agent_id = tau_proto::AgentId::parse("ack-agent").expect("agent");
        let session_id = tau_proto::SessionId::parse("ack-session").expect("session");
        let initialization_id = tau_proto::AgentInitializationId::parse("ack-load").expect("load");
        runtime.cwd_state.set_pending_ready(
            agent_id.clone(),
            session_id.clone(),
            initialization_id.clone(),
        );
        runtime.discovery_sources.insert(agent_id.clone(), None);
        let invoke = tau_proto::ToolStarted {
            model_visible_name: None,
            parent_call_id: None,
            invocation_policy: Default::default(),
            call_id: tau_proto::ToolCallId::new("ack-setter"),
            tool_name: tau_proto::ToolName::new(crate::tools::WORKDIR_TOOL_NAME),
            arguments: tau_proto::json_to_cbor(&serde_json::json!({"path":"/tmp"})),
            agent_id: agent_id.clone(),
            originator: tau_proto::PromptOriginator::User,
        };
        runtime
            .cwd_state
            .start_pending_workdir_result(
                agent_id.clone(),
                PathBuf::from("/tmp"),
                true,
                invoke.clone(),
                None,
            )
            .expect("reserve");
        let mutation = runtime
            .cwd_state
            .pending_workdir_mutation_id(&agent_id, &invoke.call_id)
            .expect("mutation");
        assert!(
            runtime
                .cwd_state
                .mark_pending_workdir_awaiting_echo(&agent_id, &invoke.call_id)
        );
        runtime
            .handle_agent_metadata_set(
                tau_proto::AgentMetadataSet {
                    agent_id: agent_id.clone(),
                    key: runtime.cwd_state.key(),
                    value: CborValue::Text(committed.to_owned()),
                    mutation_id: Some(mutation.clone()),
                    inheritable: true,
                },
                false,
            )
            .expect("metadata echo");
        runtime
            .handle_metadata_set_rejected(&tau_proto::AgentMetadataSetRejected {
                agent_id: agent_id.clone(),
                key: runtime.cwd_state.key(),
                mutation_id: mutation.clone(),
                error: "late refusal".to_owned(),
            })
            .expect("ignore refusal after echo");
        let key = runtime.cwd_state.key();
        let change = match later {
            Some(path) => Event::AgentMetadataSet(tau_proto::AgentMetadataSet {
                agent_id: agent_id.clone(),
                key,
                value: CborValue::Text(path.to_owned()),
                mutation_id: None,
                inheritable: true,
            }),
            None => Event::AgentMetadataUnset(tau_proto::AgentMetadataUnset {
                agent_id: agent_id.clone(),
                key,
            }),
        };
        runtime.handle_event(change, false).expect("later write");
        if cancel {
            runtime.handle_tool_cancel_request(tau_proto::ToolCancelRequest {
                target_call_id: invoke.call_id.clone(),
            });
        }
        assert!(
            runtime
                .cwd_state
                .pending_workdir_mutation_id(&agent_id, &invoke.call_id)
                .is_some()
        );
        let terminal_count = |frames: Vec<HarnessInputMessage>| {
            frames
                .into_iter()
                .filter(|message| {
                    let HarnessInputMessage::Emit(emit) = message else {
                        return false;
                    };
                    match emit.event.as_ref() {
                        Event::ToolCancelledReported(cancelled) => {
                            assert!(cancel);
                            assert_eq!(
                                cancelled.display.as_ref().expect("requested path").args,
                                "/tmp"
                            );
                            true
                        }
                        Event::ToolResultReported(result) => {
                            assert!(!cancel);
                            assert_eq!(committed, "/tmp");
                            assert_eq!(
                                result.result,
                                crate::tools::workdir::output(Path::new("/tmp"), true).result
                            );
                            true
                        }
                        Event::ToolErrorReported(error) => {
                            assert_eq!(committed, "/rewritten");
                            assert_eq!(error.message, "workdir-commit-mismatch");
                            assert!(format!("{:?}", error.details).contains("/rewritten"));
                            true
                        }
                        _ => false,
                    }
                })
                .count()
        };
        assert_eq!(
            terminal_count(std::iter::from_fn(|| rx.try_recv().ok()).collect()),
            0
        );
        let ack = tau_proto::HarnessAgentContextInitialized {
            session_id,
            agent_id: agent_id.clone(),
            agent_initialization_id: initialization_id,
            discovery_revision: 1,
            discovery_refreshes: vec![tau_proto::DiscoveryRefreshOutcome {
                metadata_key: runtime.cwd_state.key(),
                refresh_id: 1,
                mutation_id: Some(mutation),
                error: None,
            }],
            discovery_diagnostics: Vec::new(),
            listed_skills: Vec::new(),
            effective_skills: Vec::new(),
            agents_files: Vec::new(),
        };
        runtime
            .handle_discovery_installed(ack.clone())
            .expect("ack");
        runtime
            .handle_discovery_installed(ack)
            .expect("duplicate ack");
        assert_eq!(runtime.cwd_state.get(&agent_id), later.map(PathBuf::from));
        assert_eq!(
            terminal_count(std::iter::from_fn(|| rx.try_recv().ok()).collect()),
            1
        );
        assert!(
            runtime
                .cwd_state
                .pending_workdir_mutation_id(&agent_id, &invoke.call_id)
                .is_none()
        );
    }
}
