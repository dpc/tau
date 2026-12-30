use std::sync::Arc;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use tau_cli_term_raw::{Event, RawEvent, Term};
use tau_config::settings::CliSettings;
use tau_proto::{UiCreateAgentOutcome, UiCreateAgentResult};
use tau_shell_interaction as shell;

use super::selection_intent::{SelectionIntent, UiTarget};
use super::{EventRenderer, UiCreateResultEffect};
use crate::shell_submission::{SHELL_QUEUE_LIMIT, ShellAdmission, ShellSubmission};

const LINE: &str = "!!remote printf hello";

fn observe(client: &mut shell::Client, reply: shell::Reply) {
    let publisher = tau_proto::EventPublisher::Extension {
        name: reply.target.instance.clone(),
        instance_id: 1.into(),
        connection_id: "connection".parse().expect("connection"),
    };
    let tau_proto::HarnessInputMessage::Emit(emit) = shell::reply_message(&reply) else {
        panic!("expected shell emit")
    };
    client.observe_parts(&emit.event, Some(&publisher), false);
}

fn advertise(client: &mut shell::Client, name: &str) {
    let context = client.discover().context;
    observe(
        client,
        shell::Reply {
            context,
            target: shell::Target {
                instance: name.parse().expect("instance"),
                nonce: shell::nonce(),
            },
            response: shell::Response::Available {
                execute: true,
                complete: false,
            },
        },
    );
}

fn reserve(client: &shell::Client, slots: &Arc<ShellAdmission>, line: &str) -> ShellSubmission {
    slots
        .reserve(client.prepare_execution(line).expect("endpoint"))
        .expect("reservation")
}

/// A late shell start must append to its own transcript, even when an
/// unrelated active row shares the visible waiting row's block ID.
#[test]
fn shell_start_uses_waiting_row_anchors_only_in_selected_transcript() {
    for detached in [false, true] {
        let (_term, handle, vt) = crate::tests::setup(100, 24);
        let mut renderer = crate::tests::marker_test_renderer(handle.clone());
        let session = "session".parse::<tau_proto::SessionId>().expect("session");
        let owner = "first".parse::<tau_proto::AgentId>().expect("agent");
        let mut client = shell::Client::new(session.clone());
        advertise(&mut client, "remote");
        let slots = Arc::new(ShellAdmission::default());
        renderer.switch_agent(owner.clone());
        renderer
            .enqueue_interactive_shell(reserve(&client, &slots, LINE), Some(owner.clone()))
            .expect("enqueue first");
        let request = renderer
            .start_next_interactive_shell(&mut client)
            .expect("dispatch")
            .expect("request");
        if detached {
            renderer.switch_agent("second".parse().expect("agent"));
        }
        renderer
            .enqueue_interactive_shell(
                reserve(&client, &slots, "!remote echo waiting-shell"),
                Some(owner.clone()),
            )
            .expect("enqueue second");
        let marker = handle.new_block("marker", "");
        handle.remove_block(marker);
        renderer.show_interactive_shell_queue();
        if detached {
            renderer.with_hidden_agent(owner.clone(), |renderer| {
                let output = &renderer.resources.handle;
                // Advance the detached allocator to the row allocated just
                // before the visible queue row, without placing filler rows.
                assert!((0..64).any(|_| {
                    let filler = output.new_block("filler", "");
                    output.remove_block(filler);
                    filler == marker
                }));
                let row = output.new_block("unrelated", "detached sibling");
                output.push_above_active(row);
            });
        }
        renderer.handle(&tau_proto::Event::UiShellCommand(
            tau_proto::UiShellCommand {
                session_id: session,
                command_id: request.context.request_id.parse().expect("command ID"),
                command: "printf running-shell".to_owned(),
                include_in_context: true,
                target_agent_id: Some(owner.clone()),
            },
        ));
        handle.redraw_sync();
        let (first, second) = if detached {
            assert!(!vt.screen_contains(100, "running-shell"));
            renderer.switch_agent(owner);
            handle.redraw_sync();
            ("detached sibling", "running-shell")
        } else {
            ("running-shell", "waiting-shell")
        };
        let screen = vt.screen_text(100).join("\n");
        assert!(
            screen.find(first).expect("first row") < screen.find(second).expect("second row"),
            "{screen}"
        );
    }
}

fn stage(
    intent: &mut SelectionIntent,
    submission: ShellSubmission,
    revision: u64,
) -> UiCreateAgentResult {
    let request = crate::ui_prompt::create_user_agent(
        &"session".parse().expect("session"),
        "engineer",
        None,
        Default::default(),
    );
    intent.set_target(UiTarget::Creating);
    intent
        .stage_create(request.clone(), revision, Some(submission))
        .expect("stage");
    UiCreateAgentResult {
        session_id: request.session_id,
        request_id: request.request_id,
        outcome: UiCreateAgentOutcome::Created {
            agent_id: "created".parse().expect("agent"),
            initial_prompt: tau_proto::UiCreateAgentInitialPrompt::Absent,
        },
    }
}

#[test]
fn staged_shell_supersession_frees_only_the_slot_before_the_result() {
    let mut client = shell::Client::new("session".parse().expect("session"));
    advertise(&mut client, "remote");
    for navigate in [true, false] {
        let slots = Arc::new(ShellAdmission::default());
        let _waiting: Vec<_> = (1..SHELL_QUEUE_LIMIT)
            .map(|_| reserve(&client, &slots, "!remote true"))
            .collect();
        let try_reserve =
            || slots.reserve(client.prepare_execution("!remote next").expect("endpoint"));
        let mut intent = SelectionIntent::default();
        let result = stage(&mut intent, reserve(&client, &slots, LINE), 0);
        intent.record_editable_draft("");
        assert!(try_reserve().is_err());
        if navigate {
            intent.set_target(UiTarget::Overview);
            intent.set_target(UiTarget::Creating);
        } else {
            intent.record_editable_draft("new");
        }
        let _last = try_reserve().expect("supersession should free the slot");
        assert!(try_reserve().is_err());
        assert!(intent.has_pending_create());
        let another = crate::ui_prompt::create_user_agent(
            &result.session_id,
            "engineer",
            None,
            Default::default(),
        );
        assert_eq!(
            intent.stage_create(another, 0, None),
            Err("Agent creation is already pending.")
        );
        assert!(intent.take_created_shell(&result, 0).is_none());
        assert!(matches!(
            intent.claim_create_result(&result),
            UiCreateResultEffect::None
        ));
        assert!(!intent.has_pending_create());
    }
}

#[derive(Clone, Copy, Debug)]
enum Input {
    Verbose,
    Left,
    RemappedLeft,
    EditAndErase,
    Paste,
}

#[test]
fn staged_shell_result_respects_raw_input_before_cli_dispatch() {
    for input in [
        Input::Verbose,
        Input::Left,
        Input::RemappedLeft,
        Input::EditAndErase,
        Input::Paste,
    ] {
        for reject in [true, false] {
            check_result(input, reject);
        }
    }
}

fn check_result(input: Input, reject: bool) {
    let (mut term, handle, tx) = Term::new_virtual(
        80,
        24,
        "> ",
        Box::new(std::io::sink()),
        tau_cli_term::CursorShape::Bar,
    );
    let mut settings = CliSettings::built_in();
    if matches!(input, Input::RemappedLeft) {
        settings.bind.get_mut("Left").expect("binding").action = "agent-next".into();
    }
    term.set_bindings(crate::chat::prompt_bindings(&settings));
    handle.set_display_only_actions(crate::chat::DISPLAY_ONLY_ACTIONS);
    let key = |code, modifiers| {
        tx.send(RawEvent::Key(KeyEvent::new(code, modifiers)))
            .expect("send");
        term.get_next_event().expect("event")
    };
    handle.set_buffer(LINE.into(), LINE.len());
    assert!(
        matches!(key(KeyCode::Enter, KeyModifiers::NONE), Event::Binding(name) if name == "queue-prompt")
    );
    assert!(
        matches!(term.trigger_queue_or_accept_completion(), Event::Line(line, _) if line == LINE)
    );
    let revision = handle.last_submitted_buffer_revision().expect("revision");
    let mut renderer = EventRenderer::new(
        handle.clone(),
        tau_cli_term::CompletionData::new(),
        crate::tests::cli_test_theme(),
    );
    let selected = renderer.current_agent_state();
    let mut client = shell::Client::new("session".parse().expect("session"));
    advertise(&mut client, "remote");
    let slots = Arc::new(ShellAdmission::default());
    let mut result = stage(
        &mut selected.lock().expect("intent"),
        reserve(&client, &slots, LINE),
        revision,
    );
    if reject {
        result.outcome = UiCreateAgentOutcome::Rejected {
            agent_id: None,
            reason: tau_proto::UiCreateAgentRejection::CreationFailed,
            message: "rejected".into(),
        };
    }
    match input {
        Input::Verbose => assert!(
            matches!(key(KeyCode::Char('v'), KeyModifiers::CONTROL), Event::Binding(name) if name == "verbose-mode-toggle")
        ),
        Input::Left => {
            tx.send(RawEvent::Key(KeyEvent::new(
                KeyCode::Left,
                KeyModifiers::NONE,
            )))
            .expect("send");
            tx.send(RawEvent::Resize(81, 24)).expect("send");
            assert!(matches!(
                term.get_next_event().expect("event"),
                Event::Resize { .. }
            ));
        }
        Input::RemappedLeft => assert!(
            matches!(key(KeyCode::Left, KeyModifiers::NONE), Event::Binding(name) if name == "agent-next")
        ),
        Input::EditAndErase => {
            assert!(matches!(
                key(KeyCode::Char('a'), KeyModifiers::NONE),
                Event::BufferChanged
            ));
            let Event::Binding(action) = key(KeyCode::Backspace, KeyModifiers::NONE) else {
                panic!("expected backspace binding")
            };
            term.trigger_named_action(&action);
            assert!(handle.get_buffer().is_empty());
        }
        Input::Paste => {
            tx.send(RawEvent::Paste("new".into())).expect("send");
            assert!(matches!(
                term.get_next_event().expect("event"),
                Event::BufferChanged
            ));
        }
    }
    let owned = matches!(input, Input::Verbose | Input::Left);
    assert_eq!(handle.get_buffer_revision() == revision, owned, "{input:?}");
    let submission = renderer.take_created_shell(&result);
    assert!(renderer.take_created_shell(&result).is_none());
    let effect = renderer.claim_ui_create_result(&result);
    if !owned {
        assert!(submission.is_none());
        assert!(matches!(effect, UiCreateResultEffect::None));
    } else if reject {
        assert!(submission.is_none());
        renderer.apply_ui_create_result_effect(&effect);
        assert_eq!(handle.get_buffer(), LINE);
        assert_eq!(handle.get_cursor(), LINE.len());
        let _all_slots: Vec<_> = (0..SHELL_QUEUE_LIMIT)
            .map(|_| reserve(&client, &slots, "!remote true"))
            .collect();
    } else {
        let (agent, command) = submission.expect("submission");
        assert_eq!(agent.as_str(), "created");
        assert_eq!(
            selected.lock().expect("intent").selected_agent_id(),
            Some(&agent)
        );
        renderer
            .enqueue_interactive_shell(command, Some(agent.clone()))
            .expect("enqueue");
        let request = renderer
            .start_next_interactive_shell(&mut client)
            .expect("next")
            .expect("execute");
        assert_eq!(request.context.agent_id, Some(agent));
        assert!(!renderer.has_waiting_interactive_shell());
    }
}

#[test]
fn staged_shell_dispatch_skips_replaced_executor_and_advances_fifo() {
    let (_term, handle, _tx) = Term::new_virtual(
        80,
        24,
        "> ",
        Box::new(std::io::sink()),
        tau_cli_term::CursorShape::Bar,
    );
    let mut renderer = EventRenderer::new(
        handle,
        tau_cli_term::CompletionData::new(),
        crate::tests::cli_test_theme(),
    );
    let mut client = shell::Client::new("session".parse().expect("session"));
    advertise(&mut client, "other");
    advertise(&mut client, "remote");
    let slots = Arc::new(ShellAdmission::default());
    renderer
        .enqueue_interactive_shell(reserve(&client, &slots, "!other first"), None)
        .expect("enqueue");
    let active = renderer
        .start_next_interactive_shell(&mut client)
        .expect("next")
        .expect("execute");
    renderer
        .enqueue_interactive_shell(
            reserve(&client, &slots, LINE),
            Some("created".parse().expect("agent")),
        )
        .expect("enqueue");
    renderer
        .enqueue_interactive_shell(reserve(&client, &slots, "!other last"), None)
        .expect("enqueue");
    let _waiting: Vec<_> = (2..SHELL_QUEUE_LIMIT)
        .map(|_| reserve(&client, &slots, "!other true"))
        .collect();
    assert!(
        slots
            .reserve(client.prepare_execution("!other next").expect("endpoint"))
            .is_err()
    );
    advertise(&mut client, "remote");
    assert!(renderer.start_next_interactive_shell(&mut client).is_none());
    observe(
        &mut client,
        shell::Reply {
            context: active.context,
            target: active.target.expect("target"),
            response: shell::Response::Rejected {
                reason: "denied".into(),
            },
        },
    );
    assert!(
        renderer
            .start_next_interactive_shell(&mut client)
            .expect("next")
            .is_err()
    );
    let _returned = reserve(&client, &slots, "!other next");
    let last = renderer
        .start_next_interactive_shell(&mut client)
        .expect("next")
        .expect("execute");
    assert!(
        matches!(last.operation, shell::Operation::Execute { command, .. } if command == "last")
    );
    assert!(!renderer.has_waiting_interactive_shell());
}
