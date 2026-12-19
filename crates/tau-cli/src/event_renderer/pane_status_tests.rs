use std::io::{self, Write};
use std::sync::{Arc, Mutex};

use tau_cli_term_raw::Term;
use tau_proto::{
    AgentAttentionRequested, AgentId, AgentNavigationMode, AgentPromptId, AgentPromptTerminated,
    AgentPromptTerminationReason, AgentRuntimeState, AgentStatsUpdated, AgentTurnActivity,
    AgentWorkStatusPhase, Event, SessionReplayComplete, SessionStartReason, SessionStarted,
    UnixMicros, WorkStatusSnapshot,
};

use super::selection_intent::InitialAttachTarget;
use super::{EventRenderer, RendererDeliveryId};

/// Captures the actual serialized terminal output, taking it at sync
/// boundaries.
#[derive(Clone, Default)]
struct Capture(Arc<Mutex<Vec<u8>>>);

impl Write for Capture {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.lock().expect("capture").extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Capture {
    /// Each complete record must match verbatim: no wrapping, prose, or query.
    fn assert_reports(&self, handle: &tau_cli_term::TermHandle, expected: &[&str]) {
        handle.redraw_sync();
        self.assert_flushed_reports(expected);
    }

    /// Checks the output once its writer has synced or shut down.
    fn assert_flushed_reports(&self, expected: &[&str]) {
        let bytes = std::mem::take(&mut *self.0.lock().expect("capture"));
        let output = String::from_utf8_lossy(&bytes);
        let reports: Vec<_> = output
            .split("\x1b]7501;")
            .skip(1)
            .map(|suffix| suffix.split_once("\x1b\\").expect("OSC terminator").0)
            .collect();
        let expected: Vec<_> = expected
            .iter()
            .map(|state| format!("state={state}:app=tau"))
            .collect();
        assert_eq!(reports, expected, "{output:?}");
        assert!(!output.contains("\x1bPtmux;"), "{output:?}");
    }
}

#[test]
fn pane_tracks_only_the_live_selected_agent_across_catch_up_and_turns() {
    use AgentRuntimeState::{Idle, Running};
    use AgentWorkStatusPhase::{Blocked, Done, Waiting, Working};

    let wire = Capture::default();
    let (term, handle, _input) = Term::new_virtual(
        80,
        24,
        "> ",
        Box::new(wire.clone()),
        tau_cli_term::CursorShape::Bar,
    );
    let mut renderer = EventRenderer::new(
        handle.clone(),
        tau_cli_term::CompletionData::new(),
        tau_themes::Theme::builtin(),
    );
    let main = AgentId::parse("main").expect("main");
    let worker = AgentId::parse("worker").expect("worker");
    let session: tau_proto::SessionId = "pane-test".parse().expect("session");
    let stats = |agent: &AgentId, phase, title: &str, runtime_state, turn_activity| {
        Event::AgentStatsUpdated(AgentStatsUpdated {
            session_id: session.clone(),
            agent_id: agent.clone(),
            work_status: WorkStatusSnapshot::new(phase, Some(title.to_owned())).expect("status"),
            navigation_mode: AgentNavigationMode::Active,
            runtime_state,
            turn_activity,
            tools: Default::default(),
            context: Default::default(),
            inner_turns_total: None,
            queued_context_items: None,
            estimated_api_cost: Default::default(),
            creator_subtree_estimated_api_cost: Default::default(),
        })
    };
    let attention = |agent: &AgentId| {
        Event::AgentAttentionRequested(AgentAttentionRequested {
            agent_id: agent.clone(),
            session_id: session.clone(),
            reason: "private operator question".into(),
        })
    };
    let current =
        |agent, phase, title, runtime| stats(agent, phase, title, runtime, AgentTurnActivity::Idle);
    let completed = |agent, title| current(agent, Done, title, Idle);
    let started = |prompt_id: &str| {
        Event::AgentPromptStarted(tau_proto::AgentPromptStarted {
            agent_id: main.clone(),
            agent_prompt_id: AgentPromptId::parse(prompt_id).expect("prompt"),
            session_id: session.clone(),
            compaction_recall_blob: None,
            model: "test/model".parse().expect("model"),
            model_params: None,
            outer_turn_id: None,
            operation: tau_proto::PromptOperation::Inference,
            originator: Default::default(),
            ctx_id: None,
        })
    };
    let canceled = |prompt_id: &str| {
        Event::AgentPromptTerminated(AgentPromptTerminated {
            agent_id: main.clone(),
            agent_prompt_id: AgentPromptId::parse(prompt_id).expect("prompt"),
            reason: AgentPromptTerminationReason::Canceled,
            originator: Default::default(),
            automatic_compaction_decision: None,
        })
    };
    let mut delivery = 0;
    let mut replay = |renderer: &mut EventRenderer, event| {
        delivery += 1;
        renderer.handle_cold_attach_replay_socket_delivery(
            &event,
            UnixMicros::new(delivery),
            RendererDeliveryId::new(delivery),
        );
    };
    replay(
        &mut renderer,
        Event::SessionStarted(SessionStarted {
            session_id: session.clone(),
            reason: SessionStartReason::Resume,
        }),
    );
    replay(&mut renderer, completed(&main, "old completion"));
    replay(&mut renderer, attention(&main));
    replay(
        &mut renderer,
        current(&worker, Blocked, "blocked before this attach", Idle),
    );
    wire.assert_reports(&handle, &[]);
    renderer.handle_attach_replay_complete_socket_delivery(
        &Event::SessionReplayComplete(SessionReplayComplete {
            main_agent_id: Some(main.clone()),
            session_id: session.clone(),
            error: None,
        }),
        InitialAttachTarget::Agent(Box::new(main.clone())),
        UnixMicros::new(10),
        RendererDeliveryId::new(10),
    );
    wire.assert_reports(&handle, &["idle"]);

    // A running agent takes precedence over stale Done or any timer/wait glyph.
    renderer.handle(&stats(
        &main,
        Done,
        "old completion",
        Running,
        AgentTurnActivity::Waiting,
    ));
    wire.assert_reports(&handle, &["working"]);
    renderer.handle(&stats(
        &main,
        Done,
        "old completion",
        Running,
        AgentTurnActivity::Waiting,
    ));
    renderer.handle(&completed(&worker, "hidden completion"));
    renderer.handle(&attention(&worker));
    if let Event::AgentStatsUpdated(mut foreign) = current(&main, Blocked, "foreign", Idle) {
        foreign.session_id = "other-session".parse().expect("foreign session");
        renderer.handle(&Event::AgentStatsUpdated(foreign));
    }
    wire.assert_reports(&handle, &[]);
    renderer.handle(&current(&main, Done, "new completion", Running));
    wire.assert_reports(&handle, &[]);
    renderer.handle(&completed(&main, "new completion"));
    wire.assert_reports(&handle, &["done"]);
    renderer.handle(&completed(&main, "new completion"));
    wire.assert_reports(&handle, &[]);

    renderer.switch_agent(worker.clone());
    wire.assert_reports(&handle, &["blocked"]);
    let unload = |agent: &AgentId| {
        Event::SessionAgentUnloaded(tau_proto::SessionAgentUnloaded {
            session_id: session.clone(),
            agent_id: agent.clone(),
        })
    };
    renderer.handle(&current(&worker, Working, "again", Running));
    wire.assert_reports(&handle, &["working"]);
    renderer.handle(&completed(&worker, "fresh answer"));
    wire.assert_reports(&handle, &["blocked"]);
    renderer.handle(&unload(&worker));
    wire.assert_reports(&handle, &["idle"]);
    assert!(!renderer.has_local_attention(&worker));
    renderer.switch_agent(main.clone());
    wire.assert_reports(&handle, &[]);

    // Waits remain working, and only the explicit request wins over fresh Done.
    renderer.handle(&current(&main, Waiting, "self-resolving wait", Idle));
    wire.assert_reports(&handle, &["working"]);
    renderer.handle(&current(&main, Working, "resumed", Running));
    renderer.handle(&current(&main, Done, "answer with question", Running));
    renderer.handle(&attention(&main));
    renderer.handle(&completed(&main, "answer with question"));
    wire.assert_reports(&handle, &["blocked"]);

    // Another turn is not an answer. Only local interaction reveals Done.
    renderer.handle(&current(&main, Working, "resumed", Running));
    wire.assert_reports(&handle, &["working"]);
    renderer.handle(&completed(&main, "second answer"));
    wire.assert_reports(&handle, &["blocked"]);
    let answered = Event::AgentUserInteractionRecorded(tau_proto::AgentUserInteractionRecorded {
        agent_id: main.clone(),
    });
    renderer.handle(&answered);
    wire.assert_reports(&handle, &["done"]);
    renderer.handle(&current(&main, Blocked, "still blocked", Idle));
    renderer.handle(&attention(&main));
    renderer.handle(&answered);
    wire.assert_reports(&handle, &["blocked"]);

    // An in-flight cancel clears even a fresh Done report in that turn.
    renderer.handle(&started("prompt-cancel-first"));
    renderer.handle(&current(&main, Blocked, "stale blocker", Running));
    wire.assert_reports(&handle, &["working"]);
    renderer.handle(&current(&main, Done, "canceled completion", Running));
    renderer.handle(&canceled("prompt-cancel-first"));
    renderer.handle(&completed(&main, "canceled completion"));
    wire.assert_reports(&handle, &["idle"]);
    renderer.handle(&stats(
        &main,
        Done,
        "canceled completion",
        Idle,
        AgentTurnActivity::TimerScheduled,
    ));
    wire.assert_reports(&handle, &[]);

    // Unmarked side-conversation preemption can publish idle before the stop.
    renderer.handle(&started("prompt-idle-first"));
    renderer.handle(&current(&main, Blocked, "stale blocker", Running));
    wire.assert_reports(&handle, &["working"]);
    renderer.handle(&current(&main, Blocked, "stale blocker", Idle));
    wire.assert_reports(&handle, &["blocked"]);
    renderer.handle(&canceled("prompt-idle-first"));
    wire.assert_reports(&handle, &["idle"]);

    // A delayed repeat of that stop cannot clear another turn's completion.
    renderer.handle(&current(&main, Working, "new run", Running));
    renderer.handle(&started("prompt-successor"));
    renderer.handle(&canceled("prompt-idle-first"));
    wire.assert_reports(&handle, &["working"]);
    renderer.handle(&completed(&main, "successor completion"));
    wire.assert_reports(&handle, &["done"]);
    renderer.handle(&canceled("prompt-idle-first"));
    wire.assert_reports(&handle, &[]);
    // A standalone transaction can be canceled without a prompt stop, even
    // after the same prompt is reported again as materialized.
    let transaction = tau_proto::CompactionTransactionId::parse("compact-1").expect("transaction");
    let Event::AgentPromptStarted(mut compact) = started("prompt-compact") else {
        unreachable!()
    };
    compact.operation = tau_proto::PromptOperation::StandaloneCompaction;
    renderer.handle(&Event::AgentStandaloneCompactionStarted(
        tau_proto::AgentStandaloneCompactionStarted {
            agent_id: main.clone(),
            transaction_id: transaction.clone(),
            compact_prompt_id: compact.agent_prompt_id.clone(),
            cut: tau_proto::AgentHead::Root,
            resume_through: None,
            model: compact.model.clone(),
            operation: compact.operation,
            originator: compact.originator.clone(),
            trigger: tau_proto::StandaloneCompactionTrigger::Manual,
            supersedes: None,
        },
    ));
    renderer.handle(&current(&main, Blocked, "stale blocker", Running));
    renderer.handle(&Event::AgentPromptStarted(compact.clone()));
    compact.agent_prompt_id = AgentPromptId::parse("prompt-compact-retry").expect("retry");
    renderer.handle(&Event::AgentPromptStarted(compact));
    wire.assert_reports(&handle, &["working"]);
    renderer.handle(&Event::AgentStandaloneCompactionFailed(
        tau_proto::AgentStandaloneCompactionFailed {
            agent_id: main.clone(),
            transaction_id: transaction,
            cut: tau_proto::AgentHead::Root,
            reason: tau_proto::StandaloneCompactionFailureReason::Cancelled,
            resume_through: None,
            context_retreat: None,
            output_length_continuation: None,
            error_category: None,
            incomplete_response: None,
        },
    ));
    renderer.handle(&current(&main, Blocked, "stale blocker", Idle));
    wire.assert_reports(&handle, &["idle"]);

    // Cancellation masks the request. Forgetting the runtime must not expose
    // it.
    renderer.handle(&attention(&main));
    assert!(renderer.has_local_attention(&main));
    wire.assert_reports(&handle, &[]);
    renderer.handle(&unload(&main));
    wire.assert_reports(&handle, &[]);
    assert!(!renderer.has_local_attention(&main));

    renderer.handle(&current(&main, Working, "running at detach", Running));
    wire.assert_reports(&handle, &["working"]);
    drop(term);
    wire.assert_flushed_reports(&["idle"]);
}
