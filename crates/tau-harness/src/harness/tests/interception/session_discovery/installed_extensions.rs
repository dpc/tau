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
}

impl InstalledExtension {
    /// Starts only manual registration, with synthetic secrets and no inherited
    /// environment.
    fn start(extension: &str, config: serde_json::Value, secrets: &[(&str, &str)]) -> Self {
        let executable = std::env::var_os(format!("{}_TEST_EXECUTABLE", extension.to_uppercase()))
            .expect("set installed package executable");
        let mut child = Command::new(executable)
            .env_clear()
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
        };
        let HarnessInputMessage::Hello(hello) = process.next() else {
            panic!("expected Hello");
        };
        assert_eq!(hello.client_name.as_str(), format!("tau-ext-{extension}"));
        assert_eq!(hello.protocol_version, tau_proto::PROTOCOL_VERSION);
        process.send(HarnessOutputMessage::Configure(tau_proto::Configure {
            purpose: tau_proto::ConfigurePurpose::Runtime,
            harness_protocol_version: Some(tau_proto::PROTOCOL_VERSION),
            instance_name: crate::test_extension_name(format!("installed-{extension}")),
            tool_prefix: None,
            config: tau_proto::json_to_cbor(&config),
            state_dir: None,
            secrets: secrets
                .iter()
                .map(|(name, value)| (name.to_string(), tau_proto::SecretValue::new(*value)))
                .collect(),
            absent_optional_secrets: Default::default(),
            artifact_limits: Default::default(),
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
        std::env::var_os(format!("{}_TEST_SKILL_PATH", extension.to_uppercase()))
            .expect("set installed guide path"),
    )
    .expect("canonical installed guide");
    let markdown = std::fs::read_to_string(&guide).expect("installed guide");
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
    connect_ready_configured_extension(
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
    let startup_deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let message = process.next_before(startup_deadline);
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
                if snapshot.skills.len() == 1 && snapshot.skills[0].file_path == guide
                && snapshot.skills[0].scope == tau_proto::DiscoveryScope::Other)));
        h.handle_extension_message(&source, declaration)
            .expect("accept real snapshot");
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
    assert_eq!(skill_items.len(), 1);
    assert_eq!(
        skill_items[0].authority,
        tau_proto::ContextAuthority::ToolData
    );
    assert!(skill_items[0].content.contains(&selected.description));
    assert!(!skill_items[0].content.contains(body.trim()));
    let expanded = h
        .expand_user_skill_command(&agent, &format!(":skill {name}"))
        .expect("load real guide")
        .0;
    assert!(expanded.contains(body.trim()));
    let frozen = context.clone();
    h.handle_disconnect(&source);
    assert!(
        !h.prompt_coordination
            .context_discovery
            .skills
            .contains_key(name)
    );
    assert!(
        h.expand_user_skill_command(&agent, &format!(":skill {name}"))
            .is_ok()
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
