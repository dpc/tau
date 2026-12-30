use std::collections as path_std_collections;
use std::sync::atomic as path_std_sync_atomic;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use super::*;
fn routing_state(
    known: Arc<Mutex<Vec<String>>>,
    live: Arc<Mutex<std::collections::HashSet<String>>>,
    suspended: Arc<Mutex<std::collections::HashSet<String>>>,
) -> InputRoutingState {
    let mut navigation = AgentNavigation::default();
    for agent_id in live.lock().expect("live agents lock").iter() {
        let agent_id = tau_proto::AgentId::parse(agent_id).expect("valid agent id");
        navigation.mark_live(agent_id.clone());
        navigation.apply_stats(
            &agent_id,
            tau_proto::AgentNavigationMode::Active,
            tau_proto::AgentRuntimeState::Idle,
        );
    }
    for agent_id in suspended.lock().expect("suspended agents lock").iter() {
        let agent_id = tau_proto::AgentId::parse(agent_id).expect("valid agent id");
        navigation.apply_stats(
            &agent_id,
            tau_proto::AgentNavigationMode::Suspended,
            tau_proto::AgentRuntimeState::Idle,
        );
    }
    InputRoutingState::new(
        Arc::new(Mutex::new(SelectionIntent::default())),
        known,
        Arc::new(Mutex::new(navigation)),
        Arc::new(Mutex::new(path_std_collections::HashSet::new())),
    )
}

/// `:agent` completion starts with concrete subcommands rather than treating
/// the first token as an implicit switch.
#[test]
fn agent_completer_offers_subcommands_first() {
    let completer = build_agent_arg_completer(
        routing_state(
            Arc::new(Mutex::new(Vec::new())),
            Arc::new(Mutex::new(Default::default())),
            Arc::new(Mutex::new(Default::default())),
        ),
        Arc::new(Mutex::new(HashMap::new())),
        Arc::new(Mutex::new(HashMap::new())),
    );

    let completions = completer(&[""]);

    let entries: Vec<_> = completions
        .iter()
        .map(|item| (item.value.as_str(), item.description.as_str()))
        .collect();
    assert_eq!(
        entries,
        vec![
            ("new", "Enter explicit new-agent creation mode"),
            ("switch", "Show a known agent transcript"),
            ("load", "Restore a completed delegate from session history"),
            ("suspend", "Exclude an active agent from navigation"),
            ("resume", "Make a loaded agent always navigation-eligible"),
            ("auto", "Make a loaded agent eligible only while running"),
            ("name", "Set an agent display name"),
        ]
    );
}

#[test]
fn agent_new_takes_no_agent_id_completion() {
    // `:agent new` only clears the selected agent; it must not offer or
    // accept an agent-id argument like switch/suspend/resume do.
    let completer = build_agent_arg_completer(
        routing_state(
            Arc::new(Mutex::new(vec!["worker".to_owned()])),
            Arc::new(Mutex::new(path_std_collections::HashSet::from([
                "worker".to_owned()
            ]))),
            Arc::new(Mutex::new(Default::default())),
        ),
        Arc::new(Mutex::new(HashMap::new())),
        Arc::new(Mutex::new(HashMap::new())),
    );

    assert!(completer(&["new", ""]).is_empty());
}

/// Ensures `:suspend` resolves the selected target without optimistically
/// mutating the authoritative cache.
#[test]
fn selected_agent_suspend_alias_dispatches_existing_suspend_flow() {
    let known = Arc::new(Mutex::new(vec!["worker".to_owned()]));
    let live = Arc::new(Mutex::new(path_std_collections::HashSet::from([
        "worker".to_owned()
    ])));
    let suspended = Arc::new(Mutex::new(path_std_collections::HashSet::new()));
    let routing = routing_state(known, live.clone(), suspended.clone());
    routing.set_selected_agent(Some(agent_id("worker")));
    let messages = Arc::new(Mutex::new(Vec::new()));

    let target = handle_agent_suspend_command(&routing, None, &|message| {
        messages
            .lock()
            .expect("messages lock poisoned")
            .push(message.to_owned());
    });

    assert!(messages.lock().expect("messages lock poisoned").is_empty());
    assert_eq!(target.as_deref(), Some("worker"));
    assert!(routing.agent_is_active(&agent_id("worker")));
}

/// Ensures `:resume` resolves the selected suspended agent without changing the
/// cache before the harness snapshot arrives.
#[test]
fn selected_agent_resume_alias_dispatches_existing_resume_flow() {
    let known = Arc::new(Mutex::new(vec!["worker".to_owned()]));
    let live = Arc::new(Mutex::new(path_std_collections::HashSet::from([
        "worker".to_owned()
    ])));
    let suspended = Arc::new(Mutex::new(path_std_collections::HashSet::from([
        "worker".to_owned()
    ])));
    let routing = routing_state(known, live.clone(), suspended.clone());
    routing.set_selected_agent(Some(agent_id("worker")));
    assert_eq!(
        agent_command_effect(":resume", &routing),
        Ok(AgentCommandEffect::SetNavigation {
            agent_id: agent_id("worker"),
            action: tau_proto::UiAgentNavigationModeAction::SetActive,
        })
    );
    assert!(!routing.agent_is_active(&agent_id("worker")));
}

#[test]
fn agent_mention_completer_offers_only_active_agents() {
    // Prompt-text `@agent` completion is for routing to active agents. It
    // must not suggest suspended agents even though `:agent resume` does.
    let known = Arc::new(Mutex::new(vec!["helper".to_owned(), "worker".to_owned()]));
    let live = Arc::new(Mutex::new(path_std_collections::HashSet::from([
        "helper".to_owned(),
        "worker".to_owned(),
    ])));
    let suspended = Arc::new(Mutex::new(path_std_collections::HashSet::from([
        "helper".to_owned()
    ])));
    let completer = build_agent_mention_completer(routing_state(known, live, suspended));

    let values: Vec<_> = completer(&[""])
        .into_iter()
        .map(|item| item.value)
        .collect();

    assert_eq!(values, vec!["worker"]);
}

/// Ensures all prompt-routing completions consume the same effective set as an
/// `active-auto` agent crosses authoritative running and idle edges.
#[test]
fn active_auto_completion_follows_runtime_state() {
    let mut navigation = AgentNavigation::default();
    let helper_id = tau_proto::AgentId::parse("helper").expect("valid agent id");
    navigation.mark_live(helper_id.clone());
    navigation.apply_stats(
        &helper_id,
        tau_proto::AgentNavigationMode::ActiveAuto,
        tau_proto::AgentRuntimeState::Idle,
    );
    let navigation = Arc::new(Mutex::new(navigation));
    let routing = InputRoutingState::new(
        Arc::new(Mutex::new(SelectionIntent::default())),
        Arc::new(Mutex::new(vec!["helper".to_owned()])),
        navigation.clone(),
        Arc::new(Mutex::new(Default::default())),
    );
    let mentions = build_agent_mention_completer(routing.clone());
    let agents = build_agent_arg_completer(
        routing.clone(),
        Arc::new(Mutex::new(HashMap::new())),
        Arc::new(Mutex::new(HashMap::new())),
    );

    assert!(mentions(&[""]).is_empty());
    assert_eq!(agents(&["resume", ""])[0].value, "helper");

    navigation.lock().expect("agent navigation").apply_stats(
        &helper_id,
        tau_proto::AgentNavigationMode::ActiveAuto,
        tau_proto::AgentRuntimeState::Running,
    );
    assert_eq!(mentions(&[""])[0].value, "helper");
    assert_eq!(agents(&["switch", ""])[1].value, "helper");
    assert_eq!(agents(&["suspend", ""])[0].value, "helper");
    assert!(agents(&["resume", ""]).is_empty());

    navigation.lock().expect("agent navigation").apply_stats(
        &helper_id,
        tau_proto::AgentNavigationMode::ActiveAuto,
        tau_proto::AgentRuntimeState::Idle,
    );
    assert!(mentions(&[""]).is_empty());
    assert_eq!(agents(&["resume", ""])[0].value, "helper");
}

/// Effective eligibility is not the pinned mode: either resume spelling
/// can pin a running auto agent without changing local stats.
#[test]
fn resume_commands_pin_running_auto_only_after_authoritative_stats() {
    use tau_proto::{AgentNavigationMode, AgentRuntimeState, UiAgentNavigationModeAction};

    let worker = agent_id("worker");
    let mut navigation = AgentNavigation::default();
    navigation.mark_live(worker.clone());
    navigation.apply_stats(
        &worker,
        AgentNavigationMode::ActiveAuto,
        AgentRuntimeState::Running,
    );
    let navigation = Arc::new(Mutex::new(navigation));
    let routing = InputRoutingState::new(
        Arc::new(Mutex::new(SelectionIntent::default())),
        Arc::new(Mutex::new(vec!["worker".to_owned()])),
        navigation.clone(),
        Arc::new(Mutex::new(Default::default())),
    );
    for command in [":resume", ":agent resume"] {
        assert_eq!(
            agent_command_effect(command, &routing),
            Err(":agent resume <agent_id>".to_owned()),
        );
    }
    routing.set_selected_agent(Some(worker.clone()));
    assert!(
        routing.agent_is_active(&worker),
        "running auto is already eligible"
    );
    for command in [":resume", ":agent resume"] {
        assert_eq!(
            agent_command_effect(command, &routing),
            Ok(AgentCommandEffect::SetNavigation {
                agent_id: worker.clone(),
                action: UiAgentNavigationModeAction::SetActive,
            }),
        );
        assert_eq!(
            navigation.lock().expect("navigation").mode(&worker),
            AgentNavigationMode::ActiveAuto
        );
    }
}

#[test]
fn agent_completer_filters_active_and_suspended_agents() {
    // Suspended delegate agents should disappear from switch/suspend menus so
    // tab completion stays focused on active choices, but remain available for
    // explicit resume.
    let known = Arc::new(Mutex::new(vec!["helper".to_owned(), "worker".to_owned()]));
    let live = Arc::new(Mutex::new(path_std_collections::HashSet::from([
        "helper".to_owned(),
        "worker".to_owned(),
    ])));
    let suspended = Arc::new(Mutex::new(path_std_collections::HashSet::from([
        "helper".to_owned()
    ])));
    let completer = build_agent_arg_completer(
        routing_state(known, live, suspended),
        Arc::new(Mutex::new(HashMap::new())),
        Arc::new(Mutex::new(HashMap::new())),
    );

    let switch_values: Vec<_> = completer(&["switch", ""])
        .into_iter()
        .map(|item| item.value)
        .collect();
    let suspend_values: Vec<_> = completer(&["suspend", ""])
        .into_iter()
        .map(|item| item.value)
        .collect();
    let resume_values: Vec<_> = completer(&["resume", ""])
        .into_iter()
        .map(|item| item.value)
        .collect();

    assert_eq!(switch_values, vec!["none", "worker"]);
    assert_eq!(suspend_values, vec!["worker"]);
    assert_eq!(resume_values, vec!["helper"]);
}

/// Complete explicit-agent commands normalize one optional `@` before their
/// command-specific effect, as specified by SPEC-tau-cli-command-mode.
#[test]
fn agent_commands_accept_prefixed_references_in_canonical_effects() {
    let known = Arc::new(Mutex::new(vec!["helper".to_owned(), "worker".to_owned()]));
    let live = Arc::new(Mutex::new(path_std_collections::HashSet::from([
        "helper".to_owned(),
        "worker".to_owned(),
    ])));
    let suspended = Arc::new(Mutex::new(path_std_collections::HashSet::from([
        "helper".to_owned()
    ])));
    let routing = routing_state(known, live, suspended);

    for command in [":agent load retired", ":agent load @retired"] {
        assert_eq!(
            agent_command_effect(command, &routing).expect("load without local history"),
            AgentCommandEffect::Load(agent_id("retired"))
        );
    }
    for command in [":agent switch helper", ":agent switch @helper"] {
        assert_eq!(
            agent_command_effect(command, &routing).expect("switch effect"),
            AgentCommandEffect::Switch(Some(agent_id("helper")))
        );
    }
    for command in [":agent suspend worker", ":agent suspend @worker"] {
        assert_eq!(
            agent_command_effect(command, &routing).expect("suspend effect"),
            AgentCommandEffect::SetNavigation {
                agent_id: tau_proto::AgentId::parse("worker").expect("agent id"),
                action: tau_proto::UiAgentNavigationModeAction::SetSuspended,
            }
        );
    }
    for command in [":agent resume helper", ":agent resume @helper"] {
        assert_eq!(
            agent_command_effect(command, &routing).expect("resume effect"),
            AgentCommandEffect::SetNavigation {
                agent_id: tau_proto::AgentId::parse("helper").expect("agent id"),
                action: tau_proto::UiAgentNavigationModeAction::SetActive,
            }
        );
    }
    for command in [":agent auto worker", ":agent auto @worker"] {
        assert_eq!(
            agent_command_effect(command, &routing).expect("auto effect"),
            AgentCommandEffect::SetNavigation {
                agent_id: tau_proto::AgentId::parse("worker").expect("agent id"),
                action: tau_proto::UiAgentNavigationModeAction::SetActiveAuto,
            }
        );
    }
    for command in [
        ":agent name worker Worker name",
        ":agent name @worker Worker name",
        ":agent name\t@worker Worker name",
    ] {
        assert_eq!(
            agent_command_effect(command, &routing).expect("name effect"),
            AgentCommandEffect::SetDisplayName(AgentDisplayNameRequest {
                agent_id: tau_proto::AgentId::parse("worker").expect("agent id"),
                display_name: "Worker name".to_owned(),
            })
        );
    }
}

/// Malformed prefixed references fail at the complete command/effect boundary,
/// so the input loop can emit the error without applying any renderer or
/// protocol effect.
#[test]
fn agent_commands_reject_malformed_prefixed_references() {
    let routing = routing_state(
        Arc::new(Mutex::new(vec!["worker".to_owned()])),
        Arc::new(Mutex::new(path_std_collections::HashSet::from([
            "worker".to_owned()
        ]))),
        Arc::new(Mutex::new(Default::default())),
    );

    for command in [
        ":agent switch @",
        ":agent load @@worker",
        ":agent suspend @@worker",
        ":agent resume @bad/id",
        ":agent auto @",
        ":agent name @@worker Worker",
    ] {
        let error = agent_command_effect(command, &routing).expect_err("command must be rejected");
        assert!(error.starts_with("invalid agent id `@"), "{error}");
    }
}

/// Previous/next application navigation cycles existing agents without entering
/// the non-interactive overview.
#[test]
fn agent_cycle_dispatches_only_agent_transitions() {
    let known = Arc::new(Mutex::new(vec!["alpha".to_owned(), "bravo".to_owned()]));
    let live = Arc::new(Mutex::new(path_std_collections::HashSet::from([
        "alpha".to_owned(),
        "bravo".to_owned(),
    ])));
    let suspended = Arc::new(Mutex::new(path_std_collections::HashSet::new()));
    let routing = routing_state(known, live, suspended);
    let (wake_tx, _wake_rx) = tau_blocking_notify_channel::channel();
    let (renderer_tx, renderer_rx) = LocalRendererSender::channel(
        Arc::new(path_std_sync_atomic::AtomicU64::new(0)),
        Arc::new(Mutex::new(())),
        wake_tx,
    );

    routing.set_selected_agent(Some(agent_id("bravo")));
    assert_eq!(
        dispatch_agent_cycle(&routing, &renderer_tx, 1),
        AgentCycleAction::Select(agent_id("alpha"))
    );
    assert_eq!(routing.selected_agent_id().as_deref(), Some("alpha"));
    assert!(matches!(
        renderer_rx.try_recv().expect("agent renderer command"),
        RendererCmd::SwitchAgent { agent_id, .. } if agent_id.as_str() == "alpha"
    ));

    assert_eq!(
        dispatch_agent_cycle(&routing, &renderer_tx, 1),
        AgentCycleAction::Select(agent_id("bravo"))
    );
    assert_eq!(routing.selected_agent_id().as_deref(), Some("bravo"));
    assert!(matches!(
        renderer_rx.try_recv().expect("agent renderer command"),
        RendererCmd::SwitchAgent { agent_id, .. } if agent_id.as_str() == "bravo"
    ));

    routing.set_selected_agent(None);
    assert_eq!(
        dispatch_agent_cycle(&routing, &renderer_tx, -1),
        AgentCycleAction::Select(agent_id("bravo"))
    );
    assert!(matches!(
        renderer_rx.try_recv().expect("reverse renderer command"),
        RendererCmd::SwitchAgent { agent_id, .. } if agent_id.as_str() == "bravo"
    ));
}

/// Explicit creation owns at most one in-flight request; overview alone never
/// grants creation authority and a repeated Enter-equivalent staging attempt is
/// rejected locally.
#[test]
fn explicit_creation_stages_exactly_one_pending_request() {
    let routing = routing_state(
        Arc::new(Mutex::new(Vec::new())),
        Arc::new(Mutex::new(Default::default())),
        Arc::new(Mutex::new(Default::default())),
    );
    let request = create_user_agent_prompt(
        &"session-1".parse().expect("valid session id"),
        "engineer",
        "hello",
        CreateUserAgentPromptOptions::default(),
    );

    assert_eq!(
        routing.stage_create(request.clone(), 0, None),
        Err("Use :agent new before creating an agent.")
    );
    routing.set_target(UiTarget::Creating);
    routing
        .stage_create(request.clone(), 0, None)
        .expect("explicit creation owns first request");
    assert_eq!(
        routing.stage_create(request, 0, None),
        Err("Agent creation is already pending.")
    );
}

/// Empty Ctrl+Enter in the new-agent composer must not construct or stage a
/// create request. The next real input must still be free to create an agent.
#[test]
fn empty_submit_in_create_composer_does_not_stage_request() {
    let (term, handle, input_tx) = tau_cli_term_raw::Term::new_virtual(
        80,
        24,
        "> ",
        Box::new(std::io::sink()),
        tau_cli_term::CursorShape::Bar,
    );
    let routing = routing_state(
        Arc::new(Mutex::new(Vec::new())),
        Arc::new(Mutex::new(Default::default())),
        Arc::new(Mutex::new(Default::default())),
    );
    routing.set_target(UiTarget::Creating);
    input_tx
        .send(tau_cli_term_raw::RawEvent::Key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::CONTROL,
        )))
        .expect("empty submit");
    let tau_cli_term_raw::Event::Line(text, _) = term.get_next_event().expect("line") else {
        panic!("expected submitted line");
    };
    let request = route_create_submission(&routing, &handle, &text, None, || {
        panic!("empty input must not construct a create request");
    })
    .expect("no-op");
    assert!(request.is_none());
    assert!(!routing.has_pending_create());
    assert_eq!(routing.target(), UiTarget::Creating);
    let session_id = "session-1".parse().expect("session");
    assert!(
        route_create_submission(&routing, &handle, "real input", None, || {
            create_user_agent_prompt(
                &session_id,
                "engineer",
                "real input",
                CreateUserAgentPromptOptions::default(),
            )
        })
        .expect("nonempty create")
        .is_some()
    );
    assert!(routing.has_pending_create());
}

/// Exercises the real submission orchestration, routing and disk history with
/// a virtual raw terminal instead of a live attachment.
struct RefusedSubmission<'a> {
    handle: &'a tau_cli_term::TermHandle,
    routing: &'a InputRoutingState,
    session: &'a tau_proto::SessionId,
    history: PromptHistoryStore,
    editor: Mutex<tau_cli_term::EditorContext>,
    refused: Option<String>,
}

impl RecordedLineHandlers for RefusedSubmission<'_> {
    fn handle_known_command(&mut self, _: &str) -> Result<CommandOutcome, CliError> {
        Ok(CommandOutcome::NotHandled)
    }

    fn handle_dynamic_action(&mut self, _: &str) -> CommandOutcome {
        CommandOutcome::NotHandled
    }

    fn submit_prompt(
        &mut self,
        text: &str,
        submission: tau_cli_term::PromptSubmission,
    ) -> Option<InputLoopExit> {
        assert!(
            route_prompt_submission(
                self.routing,
                self.routing.target(),
                self.handle,
                self.session,
                text,
                PromptCommandHandling::Interpret,
                submission,
            )
            .is_err()
        );
        self.refused = Some(text.to_owned());
        None
    }

    fn command_feedback(&mut self, message: &str) {
        panic!("unexpected command feedback: {message}");
    }
}

impl SubmittedLineHandlers for RefusedSubmission<'_> {
    fn submitted_terminal(&self) -> Option<&tau_cli_term::TermHandle> {
        Some(self.handle)
    }

    fn replace_last_submitted_prompt(&mut self, _: String) {
        panic!("unrecognizable draft already had its terminal history projected");
    }

    fn finalize_last_submitted_prompt_history(&mut self) {}

    fn record_prompt_line(&mut self, record: SubmittedLineRecord<'_>) {
        assert_eq!(
            record.retain(Some(&self.history), &self.editor),
            Some(PromptHistoryAdmission::Queued)
        );
    }

    fn is_known_command_or_action(&self, _: &str) -> bool {
        false
    }

    fn command_echo(&mut self, _: &str) {
        panic!("unexpected command echo");
    }

    fn submit_literal_prompt(
        &mut self,
        _: &str,
        _: tau_cli_term::PromptSubmission,
    ) -> Option<InputLoopExit> {
        panic!("unexpected literal prompt");
    }
}

/// Local routing refusals return the exact draft but only record its safe form.
#[test]
fn local_submission_rejection_keeps_recovered_draft_private() {
    const SAMPLE: &str = "sample text from a protected draft";
    let (term, handle, _input) = tau_cli_term_raw::Term::new_virtual(
        80,
        24,
        "> ",
        Box::new(std::io::sink()),
        tau_cli_term::CursorShape::Bar,
    );
    handle.set_sensitive_prompt_policy(redact_sensitive_draft);
    let routing = routing_state(
        Arc::new(Mutex::new(Vec::new())),
        Arc::new(Mutex::new(Default::default())),
        Arc::new(Mutex::new(Default::default())),
    );
    let session: tau_proto::SessionId = "s1".parse().expect("session");
    let dir = tempfile::tempdir().expect("history directory");
    let mut handlers = RefusedSubmission {
        handle: &handle,
        routing: &routing,
        session: &session,
        history: PromptHistoryStore::for_path(dir.path().join("history")),
        editor: Mutex::default(),
        refused: None,
    };
    let slot = (
        Mutex::new(DraftSlot {
            send_content: true,
            ..Default::default()
        }),
        Condvar::new(),
    );
    for target in [
        UiTarget::Overview,
        UiTarget::Viewing(agent_id("gone")),
        UiTarget::Creating,
    ] {
        routing.set_target(target.clone());
        if target == UiTarget::Creating {
            routing
                .stage_create(
                    create_user_agent_prompt(&session, "engineer", "pending", Default::default()),
                    0,
                    None,
                )
                .expect("pending create");
        }
        handle.set_buffer(format!(":gccp connect {SAMPLE}"), 0);
        handle.set_buffer(SAMPLE.to_owned(), SAMPLE.len());
        let tau_cli_term_raw::Event::Line(line, submission) =
            term.trigger_submit_or_accept_completion()
        else {
            panic!("expected submitted line");
        };
        assert_eq!(line, SAMPLE);
        assert_eq!(handle.draft_snapshot(), (String::new(), false));
        if target == UiTarget::Creating {
            assert!(
                route_create_submission(&routing, &handle, &line, None, || {
                    panic!("a second create must not be constructed");
                })
                .is_err()
            );
        } else {
            handle_submitted_line_with_handlers(&line, submission, &mut handlers)
                .expect("handle refused line");
            assert_eq!(handlers.refused.take().as_deref(), Some(SAMPLE));
            assert_eq!(
                handlers
                    .editor
                    .lock()
                    .expect("editor context")
                    .previous_prompt
                    .as_deref(),
                Some("<redacted>")
            );
        }
        assert_eq!(handle.get_buffer(), SAMPLE);
        queue_prompt_draft_snapshot(&slot, session.clone(), None, handle.draft_snapshot());
        assert_eq!(
            slot.0
                .lock()
                .expect("draft")
                .pending
                .as_ref()
                .expect("published draft")
                .1
                .text,
            None
        );
    }
    handlers.history.wait_for_persistence();
    assert_eq!(
        handlers.history.load().expect("persisted history"),
        ["<redacted>", "<redacted>"]
    );
}

/// Production create routing stages the exact post-submit revision, suppresses
/// repeated pending submissions, and preserves both recovery owners.
#[test]
fn staged_create_revision_reaches_both_recovery_paths() {
    let (term, handle, input_tx) = tau_cli_term_raw::Term::new_virtual(
        80,
        24,
        "> ",
        Box::new(std::io::sink()),
        tau_cli_term::CursorShape::Bar,
    );
    let submit_raw_line = |text: &str| {
        handle.set_buffer(text.to_owned(), text.len());
        input_tx
            .send(tau_cli_term_raw::RawEvent::Key(KeyEvent::new(
                KeyCode::Enter,
                KeyModifiers::CONTROL,
            )))
            .expect("submit raw line");
        assert!(matches!(
            term.get_next_event().expect("submitted line"),
            tau_cli_term_raw::Event::Line(..)
        ));
    };
    let route_first_and_repeat = |routing: &InputRoutingState, first: &str| {
        routing.set_target(UiTarget::Creating);
        submit_raw_line(first);
        let submitted_revision = submitted_editor_revision(&handle);
        handle.set_buffer("later edit".to_owned(), "later edit".len());
        assert_ne!(submitted_revision, handle.get_buffer_revision());

        let session_id = "session-1".parse().expect("valid session id");
        let request = route_create_submission(routing, &handle, first, None, || {
            create_user_agent_prompt(
                &session_id,
                "engineer",
                first,
                CreateUserAgentPromptOptions::default(),
            )
        })
        .expect("first create route")
        .expect("nonempty create request");

        submit_raw_line("later edit");
        let repeated = route_create_submission(routing, &handle, "later edit", None, || {
            create_user_agent_prompt(
                &session_id,
                "engineer",
                "later edit",
                CreateUserAgentPromptOptions::default(),
            )
        });
        assert_eq!(repeated, Err("Agent creation is already pending."));
        assert_eq!(handle.get_buffer(), "later edit");
        (request, submitted_revision)
    };

    let rejected_routing = routing_state(
        Arc::new(Mutex::new(Vec::new())),
        Arc::new(Mutex::new(Default::default())),
        Arc::new(Mutex::new(Default::default())),
    );
    let (rejected, rejected_revision) = route_first_and_repeat(&rejected_routing, "rejected");
    let rejected_result = tau_proto::UiCreateAgentResult {
        request_id: rejected.request_id,
        session_id: rejected.session_id,
        outcome: tau_proto::UiCreateAgentOutcome::Rejected {
            reason: tau_proto::UiCreateAgentRejection::RoleUnavailable,
            message: "rejected".to_owned(),
            agent_id: None,
        },
    };
    assert_eq!(
        rejected_routing
            .current_agent_state
            .lock()
            .expect("selection intent")
            .test_claim_create_recovery_revision(&rejected_result),
        Some(rejected_revision)
    );

    let created_routing = routing_state(
        Arc::new(Mutex::new(Vec::new())),
        Arc::new(Mutex::new(Default::default())),
        Arc::new(Mutex::new(Default::default())),
    );
    let (created, created_revision) = route_first_and_repeat(&created_routing, "delayed failure");
    let request_id = created.request_id.clone();
    let ctx_id = created.ctx_id.clone().expect("create context");
    let created_agent = agent_id("created-agent");
    let created_result = tau_proto::UiCreateAgentResult {
        request_id: created.request_id,
        session_id: created.session_id,
        outcome: tau_proto::UiCreateAgentOutcome::Created {
            agent_id: created_agent.clone(),
            initial_prompt: tau_proto::UiCreateAgentInitialPrompt::Queued,
        },
    };
    assert_eq!(
        created_routing
            .current_agent_state
            .lock()
            .expect("selection intent")
            .test_claim_create_recovery_revision(&created_result),
        None
    );
    let failed = Event::AgentPromptFailed(tau_proto::AgentPromptFailed {
        recalled: false,
        request_id,
        agent_id: created_agent,
        ctx_id,
        stage: tau_proto::AgentPromptFailureStage::Submission,
        message: "failed".to_owned(),
    });
    assert_eq!(
        created_routing
            .current_agent_state
            .lock()
            .expect("selection intent")
            .test_claim_initial_failure_revision(&failed),
        Some(created_revision)
    );
    drop(term);
}

/// Agent-list commands show the current status-bar phase/activity and task
/// title alongside the display name, but still insert the canonical bare agent
/// id.
#[test]
fn agent_completer_shows_live_status_without_changing_insertion() {
    let known = Arc::new(Mutex::new(vec!["helper".to_owned(), "worker".to_owned()]));
    let names = Arc::new(Mutex::new(HashMap::from([(
        agent_id("worker"),
        "Investigate worker".to_owned(),
    )])));
    let live = Arc::new(Mutex::new(path_std_collections::HashSet::from([
        "helper".to_owned(),
        "worker".to_owned(),
    ])));
    let suspended = Arc::new(Mutex::new(path_std_collections::HashSet::from([
        "helper".to_owned()
    ])));
    let statuses = Arc::new(Mutex::new(HashMap::from([
        (agent_id("worker"), "🚀✨ Read logs".to_owned()),
        (agent_id("helper"), "⏳💤 Awaiting review".to_owned()),
    ])));
    let completer = build_agent_arg_completer(
        routing_state(known, live, suspended),
        names,
        statuses.clone(),
    );

    for command in ["switch", "suspend", "auto", "name"] {
        let completions = completer(&[command, "@worker"]);
        assert_eq!(completions[0].value, "worker");
        assert_eq!(
            completions[0].description,
            "🚀✨ Read logs Investigate worker"
        );
    }
    let resume = completer(&["resume", "@helper"]);
    assert_eq!(resume[0].value, "helper");
    assert_eq!(resume[0].description, "⏳💤 Awaiting review helper");
    assert_eq!(completer(&["switch", "none"])[0].description, "none");
    statuses
        .lock()
        .expect("statuses")
        .insert(agent_id("worker"), "✅💤 Done".to_owned());
    assert_eq!(
        completer(&["switch", "worker"])[0].description,
        "✅💤 Done Investigate worker",
    );
}

/// Typing an optional `@` filters the same agent set and completes back to the
/// existing canonical bare-id command text without duplicate or `none` entries.
#[test]
fn agent_completer_accepts_prefixed_needles_and_returns_canonical_ids() {
    let known = Arc::new(Mutex::new(vec!["helper".to_owned(), "worker".to_owned()]));
    let live = Arc::new(Mutex::new(path_std_collections::HashSet::from([
        "helper".to_owned(),
        "worker".to_owned(),
    ])));
    let completer = build_agent_arg_completer(
        routing_state(known, live, Arc::new(Mutex::new(Default::default()))),
        Arc::new(Mutex::new(HashMap::new())),
        Arc::new(Mutex::new(HashMap::new())),
    );

    let values: Vec<_> = completer(&["switch", "@work"])
        .into_iter()
        .map(|item| item.value)
        .collect();
    assert_eq!(values, vec!["worker"]);

    let values: Vec<_> = completer(&["switch", "@"])
        .into_iter()
        .map(|item| item.value)
        .collect();
    assert_eq!(values, vec!["helper", "worker"]);
}

fn groups() -> Vec<tau_proto::HarnessRoleGroup> {
    vec![
        tau_proto::HarnessRoleGroup {
            name: "engineer".to_owned(),
            roles: vec![
                "engineer-junior".to_owned(),
                "engineer".to_owned(),
                "engineer-senior".to_owned(),
            ],
        },
        tau_proto::HarnessRoleGroup {
            name: "assistant".to_owned(),
            roles: vec!["assistant".to_owned()],
        },
        tau_proto::HarnessRoleGroup {
            name: "manager".to_owned(),
            roles: vec!["manager".to_owned()],
        },
    ]
}

#[test]
fn group_cycle_returns_to_last_runtime_role_for_group() {
    // Tab moves between groups, but returning to a group should restore the
    // role the user last used in that group during this process.
    let groups = groups();
    let mut memory = HashMap::new();
    memory.insert("engineer".to_owned(), "engineer-senior".to_owned());

    assert_eq!(
        next_role_in_groups(Some("manager"), &groups, false, &memory).as_deref(),
        Some("engineer-senior")
    );
}

#[test]
fn group_cycle_ignores_stale_runtime_group_memory() {
    // Role availability can change after startup, so stale remembered roles
    // must not win over the currently configured group contents.
    let groups = groups();
    let mut memory = HashMap::new();
    memory.insert("engineer".to_owned(), "missing-engineer".to_owned());

    assert_eq!(
        next_role_in_groups(Some("manager"), &groups, false, &memory).as_deref(),
        Some("engineer-junior")
    );
}

/// A promptless create holds the local command until its exact live result.
/// Exercise real endpoint discovery and construct the wire execution request.
#[test]
fn staged_shell_creation_binds_one_execution_to_the_created_agent() {
    use tau_shell_interaction as shell;
    let session: tau_proto::SessionId = "session".parse().expect("session");
    let mut client = shell::Client::new(session.clone());
    let target = shell::Target {
        instance: "remote".parse().expect("instance"),
        nonce: shell::nonce(),
    };
    let reply = shell::Reply {
        context: client.discover().context,
        target: target.clone(),
        response: shell::Response::Available {
            execute: true,
            complete: false,
        },
    };
    let HarnessInputMessage::Emit(emit) = shell::reply_message(&reply) else {
        panic!("advertisement")
    };
    let publisher = tau_proto::EventPublisher::Extension {
        name: target.instance.clone(),
        instance_id: 1.into(),
        connection_id: "shell-connection".parse().expect("connection"),
    };
    client.observe_parts(&emit.event, Some(&publisher), false);
    let command = client
        .prepare_execution("!!remote printf hello")
        .expect("advertised executor");
    let command = Arc::new(ShellAdmission::default())
        .reserve(command)
        .expect("queue reservation");
    let mut intent = SelectionIntent::default();
    intent.set_target(UiTarget::Creating);
    let request = crate::ui_prompt::create_user_agent(
        &session,
        "engineer-junior",
        None,
        CreateUserAgentPromptOptions {
            ephemeral: true,
            ..Default::default()
        },
    );
    assert!(request.initial_prompt.is_none() && request.ctx_id.is_none() && request.ephemeral);
    assert_eq!(request.role, "engineer-junior");
    intent
        .stage_create(request.clone(), 7, Some(command))
        .expect("first submit");
    let result = tau_proto::UiCreateAgentResult {
        session_id: session,
        request_id: request.request_id,
        outcome: tau_proto::UiCreateAgentOutcome::Created {
            agent_id: agent_id("created"),
            initial_prompt: tau_proto::UiCreateAgentInitialPrompt::Absent,
        },
    };
    let mut stale = intent.clone();
    stale.set_target(UiTarget::Overview);
    assert!(stale.take_created_shell(&result, 7).is_none());
    assert!(intent.clone().take_created_shell(&result, 8).is_none());
    let mut foreign = result.clone();
    foreign.request_id.push('x');
    assert!(intent.take_created_shell(&foreign, 7).is_none());
    let (agent, prepared) = intent.take_created_shell(&result, 7).expect("owned result");
    assert!(intent.take_created_shell(&result, 7).is_none());
    let execution = client
        .start_execution(prepared.command, Some(agent))
        .expect("execute");
    assert_eq!(execution.context.agent_id, Some(agent_id("created")));
    assert_eq!(execution.target, Some(target));
    assert_eq!(
        execution.operation,
        shell::Operation::Execute {
            command: "printf hello".into(),
            include_in_context: true
        }
    );
}
