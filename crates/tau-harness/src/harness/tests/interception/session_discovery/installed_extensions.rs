//! Opt-in acceptance of separately packaged bridge skills, without provider
//! I/O.

use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

use tau_proto::{HarnessInputReader, HarnessOutputMessage, HarnessOutputWriter};

use super::*;

/// Owns the installed process so assertion failures cannot leave it running.
struct InstalledExtension {
    /// Executable under test, killed and reaped on every exit path.
    child: Child,
    /// Decoded real producer frames, with bounded waits in the test thread.
    messages: Receiver<HarnessInputMessage>,
    /// Harness-to-extension transport.
    writer: HarnessOutputWriter<std::process::ChildStdin>,
    /// Disposable home and extension state, retained until the process exits.
    _home: TempDir,
}

impl InstalledExtension {
    /// Starts only manual registration, with synthetic secrets and no inherited
    /// environment.
    fn start(extension: &str, config: serde_json::Value, secrets: &[(&str, &str)]) -> Self {
        let executable = std::env::var_os(format!(
            "{}_TEST_EXECUTABLE",
            extension.to_uppercase().replace('-', "_")
        ))
        .expect("set installed package executable");
        let home = TempDir::new().expect("isolated extension home");
        let mut command = Command::new("unshare");
        command
            .args(["--user", "--map-root-user", "--net"])
            .arg(executable);
        let mut child = command
            .env_clear()
            .env("HOME", home.path())
            .env("XDG_CONFIG_HOME", home.path().join("config"))
            .env("XDG_DATA_HOME", home.path().join("data"))
            .current_dir(home.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("start installed extension");
        let stdout = child.stdout.take().expect("stdout");
        let writer = HarnessOutputWriter::new(child.stdin.take().expect("stdin"));
        let (sender, messages) = mpsc::channel();
        std::thread::spawn(move || {
            let mut reader = HarnessInputReader::new(stdout);
            while let Some(message) = reader.read_message().expect("decode producer frame") {
                if sender.send(message).is_err() {
                    break;
                }
            }
        });
        let mut process = Self {
            child,
            messages,
            writer,
            _home: home,
        };
        let HarnessInputMessage::Hello(hello) = process.next() else {
            panic!("expected Hello");
        };
        assert_eq!(hello.client_name.as_str(), format!("tau-ext-{extension}"));
        assert_eq!(hello.protocol_version, tau_proto::PROTOCOL_VERSION);
        eprintln!("{extension} installed identity: {:?}", hello.build_identity);
        process.send(HarnessOutputMessage::Configure(tau_proto::Configure {
            purpose: tau_proto::ConfigurePurpose::Runtime,
            harness_protocol_version: Some(tau_proto::PROTOCOL_VERSION),
            instance_name: crate::test_extension_name(format!("installed-{extension}")),
            tool_prefix: None,
            config: tau_proto::json_to_cbor(&config),
            state_dir: Some(process._home.path().join("state")),
            secrets: secrets
                .iter()
                .map(|(name, value)| (name.to_string(), tau_proto::SecretValue::new(*value)))
                .collect(),
            absent_optional_secrets: Default::default(),
            blob_limits: Default::default(),
            settings_files: Default::default(),
        }));
        process
    }

    /// Bounds every producer response rather than hanging on readiness
    /// failures.
    fn next(&self) -> HarnessInputMessage {
        self.next_before(Instant::now() + Duration::from_secs(10))
    }

    /// Uses one absolute deadline for a multi-frame exchange, including
    /// chatter.
    fn next_before(&self, deadline: Instant) -> HarnessInputMessage {
        let remaining = deadline
            .checked_duration_since(Instant::now())
            .filter(|remaining| !remaining.is_zero())
            .expect("installed producer exchange exceeded ten seconds");
        self.messages
            .recv_timeout(remaining)
            .expect("installed producer response within ten seconds")
    }

    /// Sends one framed harness message.
    fn send(&mut self, message: HarnessOutputMessage) {
        self.writer.write_message(&message).expect("write frame");
        self.writer.flush().expect("flush frame");
    }
}

/// Each independently packaged producer must pass the same real admission and
/// frozen inventory oracle; no live service or credentials are needed.
#[test]
#[ignore = "requires seven installed packages and Linux user/network namespaces"]
fn installed_remaining_extension_skills_discovery_and_frozen_lifecycle() {
    installed_skill_discovery_and_frozen_lifecycle(
        "xmpp",
        serde_json::json!({
            "jid": "tau@example.invalid", "password_secret": "password",
            "allowed_jids": ["human@example.invalid"],
            "default_recipient": "human@example.invalid",
            "routing": {"mode": "direct_resource"}
        }),
        &[("password", "synthetic-not-a-credential")],
    );
    installed_skill_discovery_and_frozen_lifecycle(
        "rostra",
        serde_json::json!({"identity_mnemonic_secret": "identity"}),
        &[(
            "identity",
            "clay eyebrow melody february pencil bench post earn clay eyebrow melody february pencil bench post earn clay eyebrow melody february pencil bench post enhance",
        )],
    );
    installed_skill_discovery_and_frozen_lifecycle(
        "swarm",
        serde_json::json!({
            "endpoint": {"peer_id": "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a"},
            "credential_id": "offline-fixture", "credential_secret": "secret",
            "hostname": "offline-fixture"
        }),
        &[("secret", "disposable-not-a-real-credential")],
    );
    installed_skill_discovery_and_frozen_lifecycle(
        "github-standalone",
        serde_json::json!({
            "token_secret": "token", "identity_key_secret": "identity",
            "repositories": ["fixture-owner/fixture-repository"],
            "actors": {"mode": "explicit", "user_ids": [42]}, "register_on_start": false
        }),
        &[
            ("token", "synthetic-not-a-github-token"),
            ("identity", &"11".repeat(32)),
        ],
    );
    installed_skill_discovery_and_frozen_lifecycle(
        "discord",
        serde_json::json!({
            "bot_token_secret": "token", "identity_key_secret": "identity",
            "allowed_user_ids": [10],
            "conversations": [{"alias": "fixture", "guild_id": 20, "channel_id": 30}]
        }),
        &[
            ("token", "synthetic-token"),
            ("identity", "disposable synthetic identity key bytes"),
        ],
    );
    installed_skill_discovery_and_frozen_lifecycle(
        "telegram",
        serde_json::json!({
            "mode": "gateway_fixed_chat_send",
            "gateway_socket_path": "/nonexistent/telegram-skill-fixture.sock",
            "gateway_client_secret": "fixture",
            "allowed_agent_ids": ["assistant-skill-fixture"]
        }),
        &[("fixture", &"11".repeat(32))],
    );
    installed_skill_discovery_and_frozen_lifecycle(
        "pim",
        serde_json::json!({
            "email": {"enable": true, "accounts": []},
            "calendar": {"enable": true, "accounts": []}
        }),
        &[],
    );
}

impl Drop for InstalledExtension {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Proves the real installed source wins without a core duplicate, supplies
/// only lazy ToolData advertisements, and survives source disconnect in frozen
/// agents. Run explicitly with SLACK_TEST_EXECUTABLE and SLACK_TEST_SKILL_PATH;
/// ordinary workspace tests must not depend on an unpublished external package.
#[test]
#[ignore = "requires a separately installed Slack package and its immutable guide"]
fn installed_slack_skill_discovery_and_frozen_lifecycle() {
    installed_skill_discovery_and_frozen_lifecycle(
        "slack",
        serde_json::json!({
            "app_token_secret": "app",
            "bot_token_secret": "bot",
            "register_on_start": false,
            "allowed_user_ids": ["U123"],
            "conversations": [{
                "alias": "synthetic",
                "conversation_id": "C123",
                "kind": "channel",
                "receive": "mentions_only"
            }]
        }),
        &[
            ("app", "synthetic-app-token"),
            ("bot", "synthetic-bot-token"),
        ],
    );
}

/// Exercises real Zulip package declarations without registering an agent or
/// opening an event queue or relying on a same-named core duplicate.
#[test]
#[ignore = "requires a separately installed Zulip package and its immutable guide"]
fn installed_zulip_skill_discovery_and_frozen_lifecycle() {
    installed_skill_discovery_and_frozen_lifecycle(
        "zulip",
        serde_json::json!({
            "register_on_start": false,
            "allowed_user_ids": [42],
            "site": "https://chat.example.test",
            "bot_email_secret": "email",
            "api_key_secret": "key",
            "identity_key_secret": "identity"
        }),
        &[
            ("email", "bot@example.test"),
            ("key", "synthetic-api-key"),
            ("identity", "stable-synthetic-identity"),
        ],
    );
}

/// Runs the same source-selection and agent-lifecycle oracle for each installed
/// bridge, keeping transport and persistence assertions identical.
fn installed_skill_discovery_and_frozen_lifecycle(
    extension: &str,
    config: serde_json::Value,
    secrets: &[(&str, &str)],
) {
    let name = format!("tau-self-knowledge-ext-{extension}");
    let name = name.as_str();
    let guide = std::fs::canonicalize(
        std::env::var_os(format!(
            "{}_TEST_SKILL_PATH",
            extension.to_uppercase().replace('-', "_")
        ))
        .expect("set installed guide path"),
    )
    .expect("canonical installed guide");
    let markdown = std::fs::read_to_string(&guide).expect("installed guide");
    let (metadata, diagnostics) = tau_skills::load_skill_from_content(&markdown, &guide);
    assert!(diagnostics.is_empty());
    let metadata = metadata.expect("installed frontmatter");
    let (_, body) = tau_skills::parse_frontmatter(&markdown);
    let tmp = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(tmp.path()).expect("harness");
    // A reintroduced core duplicate could mask the installed source using its
    // newer build timestamp; reject it rather than changing precedence.
    assert!(
        !h.prompt_coordination
            .context_discovery
            .skill_candidates
            .contains_key(name)
    );
    let source = crate::test_connection_id(format!("installed-{extension}"));
    let sink = connect_ready_configured_extension(
        &mut h,
        source.as_str(),
        &format!("installed-{extension}"),
        tau_proto::ClientKind::Tool,
    );
    h.extensions
        .entries
        .get_mut(&source)
        .expect("configured entry")
        .state = path_crate_extension::ExtensionState::Handshaking;
    let mut process = InstalledExtension::start(extension, config, secrets);
    h.runtime_io
        .bus
        .set_protocol_version(&source, tau_proto::PROTOCOL_VERSION);
    let startup_deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let message = process.next_before(startup_deadline);
        if let HarnessInputMessage::ExtensionDataRequest(request) = message {
            // PIM initializes its ordinary RPC-backed storage during Configure.
            // Supply disposable empty state, not operator data.
            assert_eq!(extension, "pim");
            let result = match request.op {
                tau_proto::ExtensionDataRequestOp::ReadFile { .. } => {
                    tau_proto::ExtensionDataResultPayload::Error {
                        kind: tau_proto::ExtensionDataErrorKind::NotFound,
                        message: "empty installed-test state".to_owned(),
                    }
                }
                tau_proto::ExtensionDataRequestOp::WriteFile { path, .. } => {
                    assert_eq!(path.as_str(), "state-v0.json");
                    tau_proto::ExtensionDataResultPayload::Ok {
                        value: tau_proto::ExtensionDataValue::WriteFile,
                    }
                }
                op => panic!("unexpected startup storage operation: {op:?}"),
            };
            process.send(HarnessOutputMessage::ExtensionDataResult(Box::new(
                tau_proto::ExtensionDataResult {
                    request_id: request.request_id,
                    result,
                },
            )));
            continue;
        }
        let ready = matches!(message, HarnessInputMessage::Ready(_));
        h.handle_extension_message(&source, message)
            .expect("accept real startup frame");
        if ready {
            break;
        }
    }
    assert!(
        h.prompt_coordination
            .context_discovery
            .session_context_providers
            .contains(&source)
    );
    assert!(
        !h.prompt_coordination
            .context_discovery
            .skills
            .contains_key(name)
    );
    // Initial and replayed session starts must each produce an ordered complete
    // snapshot/readiness pair accepted through the normal harness boundary.
    for (reason, replay) in [
        (tau_proto::SessionStartReason::Initial, false),
        (tau_proto::SessionStartReason::Resume, true),
    ] {
        process.send(HarnessOutputMessage::Deliver(tau_proto::EventDelivery {
            agent_observation: None,
            prompt_trigger_fresh: None,
            tool_start_observer: false,
            event: Box::new(Event::SessionStarted(tau_proto::SessionStarted {
                session_id: h.session_runtime.current_session_id.clone(),
                reason,
            })),
            replay,
            publisher: Some(tau_proto::EventPublisher::Harness),
            recorded_at: None,
        }));
        let declaration = process.next();
        assert!(matches!(&declaration,
            HarnessInputMessage::Emit(emit)
            if !emit.persist && matches!(emit.event.as_ref(),
                Event::ExtensionSessionDiscoverySnapshotDeclared(snapshot)
                if snapshot.skills.is_empty() && snapshot.catalog.as_ref().is_some_and(|c|
                    c.skills.len() == 1 && c.skills[0].reference_path == guide))));
        h.handle_extension_message(&source, declaration)
            .expect("accept real snapshot");
        let accepted = sink
            .lock()
            .expect("producer sink")
            .iter()
            .rev()
            .find_map(|frame| match frame.frame {
                HarnessOutputMessage::SkillCatalogAccepted(id) => Some(id),
                _ => None,
            })
            .expect("accepted package catalog");
        process.send(HarnessOutputMessage::SkillCatalogAccepted(accepted));
        let ready = process.next();
        assert!(matches!(&ready, HarnessInputMessage::Emit(emit)
            if !emit.persist && matches!(emit.event.as_ref(), Event::ExtensionSessionContextReady(_))));
        h.handle_extension_message(&source, ready)
            .expect("accept real readiness");
    }
    let selected = &h.prompt_coordination.context_discovery.skills[name];
    assert_eq!(selected.source.file_path(), Some(guide.as_path()));
    assert_eq!(selected.source_id, source);
    assert_eq!(selected.scope, tau_proto::DiscoveryScope::Other);
    assert_eq!(selected.description, metadata.description);
    assert_eq!(selected.visibility, metadata.visibility);
    let expected_advertise = matches!(extension, "telegram" | "slack" | "zulip");
    assert_eq!(selected.add_to_prompt, expected_advertise);
    assert!(selected.user_invocable);
    assert!(!selected.disable_model_invocation);
    if extension == "pim" {
        let companion = guide.with_extension("harness.yaml");
        let defaults = std::fs::read_to_string(companion).expect("installed PIM companion");
        assert!(body.contains(defaults.trim()));
        assert!(!body.contains("{pim_config}"));
    }
    let role = h.config.selected_role.clone();
    let cid = h.create_durable_user_agent(h.session_runtime.current_session_id.clone(), &role);
    let agent = durable_agent_id_for_conversation(&h, &cid);
    h.ensure_loaded_agent_for_agent(&cid, &agent);
    let advertised = InternalToolHost::new(&mut h).discovered_skills(&cid);
    let selected = advertised
        .iter()
        .find(|skill| skill.name == name)
        .expect("model inventory");
    assert_eq!(selected.source.label(), guide.display().to_string());
    assert_eq!(prompt_created_count(&h), 0);
    let context = h
        .session_runtime
        .agent_store
        .agent(agent.as_str())
        .expect("agent")
        .initialization_context()
        .expect("frozen context")
        .clone();
    let skill_items = context
        .discovery_items
        .iter()
        .filter(|item| item.identity == format!("skill:{name}"))
        .collect::<Vec<_>>();
    assert_eq!(skill_items.len(), usize::from(expected_advertise));
    if let Some(item) = skill_items.first() {
        assert_eq!(item.authority, tau_proto::ContextAuthority::ToolData);
        assert!(item.content.contains(&selected.description));
        assert!(!item.content.contains(body.trim()));
    }
    let mut prompt = PendingPrompt::human_ui(format!(":skill {name}"));
    prompt.expand_user_skill_on_dispatch = true;
    h.submit_prompt_to_agent(
        h.session_runtime.current_session_id.clone(),
        agent.as_str(),
        prompt.clone(),
    )
    .expect("queue installed guide");
    let read = sink
        .lock()
        .expect("producer sink")
        .iter()
        .rev()
        .find_map(|frame| match frame.frame {
            HarnessOutputMessage::SkillRead(read) => Some(read),
            _ => None,
        })
        .expect("owner-directed package read");
    process.send(HarnessOutputMessage::SkillRead(read));
    h.handle_extension_message(&source, process.next())
        .expect("accept producer reply");
    let expanded = event_log_events(&h)
        .into_iter()
        .find_map(|event| match event {
            Event::AgentPromptSubmitted(p) if p.agent_id == agent => Some(p.text),
            _ => None,
        })
        .expect("submitted package guide");
    assert!(expanded.contains(body.trim()));
    let created = read_nth_prompt_created(&h, 0);
    h.handle_provider_response_finished(provider_text_response(
        &created.agent_prompt_id,
        created.agent_id,
        "done",
    ))
    .expect("settle fixture response");
    let frozen = context.clone();
    h.handle_disconnect(&source);
    assert!(
        !h.prompt_coordination
            .context_discovery
            .skills
            .contains_key(name)
    );
    h.submit_prompt_to_agent(
        h.session_runtime.current_session_id.clone(),
        agent.as_str(),
        prompt,
    )
    .expect("accept command after disconnect");
    assert_eq!(
        prompt_created_count(&h),
        1,
        "disconnect must not fall back to a local path"
    );
    let absent = h.create_durable_user_agent(h.session_runtime.current_session_id.clone(), &role);
    let absent_agent = durable_agent_id_for_conversation(&h, &absent);
    h.ensure_loaded_agent_for_agent(&absent, &absent_agent);
    assert!(
        h.expand_user_skill_command(&absent_agent, &format!(":skill {name}"))
            .is_err()
    );
    let records = h
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(agent.as_str())
        .expect("durable agent records")
        .to_vec();
    let cold = tau_core::AgentTree::try_from_events(agent.clone(), &records)
        .expect("cold replay of real selected source");
    assert_eq!(cold.initialization_context(), Some(&frozen));
    h.shutdown().expect("shutdown");
}
