use super::*;

fn id(byte: u8) -> ObservationId {
    ObservationId::from_bytes([byte; 16])
}

fn fact(byte: u8, seq: u64, kind: FactKind) -> Fact {
    Fact {
        seq: PersistedAgentEventSeq::new(seq),
        observation_id: id(byte),
        at: UnixMicros::new(seq + 10),
        clock_regressions: 0,
        kind,
    }
}

fn classified(byte: u8, seq: u64, call: ToolCallRef, terminal: u8) -> Fact {
    fact(
        byte,
        seq,
        FactKind::TerminalClassified(tau_proto::AgentToolTerminalClassified {
            call,
            terminal: id(terminal),
            cause: tau_proto::ToolTerminalCause::Completed,
        }),
    )
}

fn wait_facts(activation_kind: FactKind) -> Vec<Fact> {
    let wait_call = ToolCallRef {
        declaration: id(1),
        item_index: 0,
    };
    vec![
        fact(
            1,
            0,
            FactKind::Declaration(vec![(wait_call, ToolCallId::from("wait-call"))]),
        ),
        fact(
            2,
            1,
            FactKind::WaitObserved(tau_proto::AgentToolWaitObserved {
                wait_call,
                mode: ToolWaitMode::ActivatingInput {
                    effective_timeout_minutes: 5,
                },
            }),
        ),
        fact(
            3,
            2,
            FactKind::WaitRegistered(tau_proto::AgentToolWaitRegistered {
                wait_observation: id(2),
                wait_call,
                mode: ToolWaitMode::ActivatingInput {
                    effective_timeout_minutes: 5,
                },
            }),
        ),
        fact(4, 3, activation_kind),
        classified(7, 3, wait_call, 5),
        fact(
            5,
            4,
            FactKind::CanonicalTerminal {
                call_id: ToolCallId::from("wait-call"),
                phase: Some(ToolSourcePhase::Foreground),
            },
        ),
        fact(
            6,
            5,
            FactKind::WaitSettled(tau_proto::AgentToolWaitSettled {
                wait_observation: id(2),
                wait_call,
                registration: Some(id(3)),
                wait_terminal: id(5),
                outcome: ToolWaitOutcome::InputAvailable { activation: id(4) },
            }),
        ),
    ]
}

fn call(byte: u8) -> ToolCallRef {
    ToolCallRef {
        declaration: id(byte),
        item_index: 0,
    }
}

fn settlement(registration: bool, outcome: ToolWaitOutcome) -> tau_proto::AgentToolWaitSettled {
    tau_proto::AgentToolWaitSettled {
        wait_observation: id(2),
        wait_call: call(1),
        registration: registration.then(|| id(3)),
        wait_terminal: id(5),
        outcome,
    }
}

/// Typed activating-input waits expose only effective timeout and validated
/// activation metadata with an exact top-level key set.
#[test]
fn wait_projection_is_content_free_and_exact() {
    let agent_id = AgentId::parse("agent-wait").expect("agent id");
    let facts = wait_facts(FactKind::Activation(
        tau_proto::ActivationKind::WatchNotification,
    ));
    let index = Index::new(&agent_id, &facts).expect("observation index");
    let mut waits = Intervals::default();
    let rows = wait_rows(
        &agent_id,
        Some(UnixMicros::new(10)),
        &facts,
        &index,
        &mut waits,
    )
    .expect("wait rows");
    assert_eq!(
        serde_json::to_value(waits).expect("coverage"),
        json!({"occurrences":1,"elapsed_reported":1,"recorded_at_wall_elapsed_sum_us":2})
    );
    let row = rows[0].value.as_object().expect("wait row");
    assert_eq!(row["mode"], "activating_input");
    assert_eq!(row["effective_timeout_minutes"], 5);
    assert_eq!(row["registration"], "active");
    assert_eq!(row["outcome"], "input_available");
    assert_eq!(row["source_resolution"], "resolved");
    assert_eq!(row["activation_kind"], "watch_notification");
    assert!(!row.contains_key("requested_timeout_minutes"));
    assert_eq!(
        row.keys()
            .map(String::as_str)
            .collect::<std::collections::BTreeSet<_>>(),
        std::collections::BTreeSet::from([
            "record_type",
            "agent_id",
            "journal_seq",
            "observed_at_us",
            "wait_call",
            "mode",
            "effective_timeout_minutes",
            "registration",
            "terminal_journal_seq",
            "terminal_at_us",
            "outcome",
            "activation",
            "source_resolution",
            "activation_kind",
            "active_wait_us",
            "activation_to_wait_terminal_us",
        ])
    );
}

/// A missing activation endpoint remains a delivered input outcome while its
/// local source evidence is explicitly unavailable.
#[test]
fn wait_projection_marks_missing_activation_source_not_selected() {
    let agent_id = AgentId::parse("agent-wait").expect("agent id");
    let mut facts = wait_facts(FactKind::Activation(
        tau_proto::ActivationKind::WatchNotification,
    ));
    facts.retain(|fact| fact.observation_id != id(4));
    let index = Index::new(&agent_id, &facts).expect("observation index");
    let rows = wait_rows(
        &agent_id,
        Some(UnixMicros::new(10)),
        &facts,
        &index,
        &mut Intervals::default(),
    )
    .expect("wait rows");
    let row = rows[0].value.as_object().expect("wait row");
    assert_eq!(row["outcome"], "input_available");
    assert_eq!(row["activation"], json!(id(4)));
    assert_eq!(row["source_resolution"], "source_not_selected");
    assert!(!row.contains_key("activation_kind"));
    assert!(!row.contains_key("activation_to_wait_terminal_us"));
}

/// A selected unrelated event cannot masquerade as an activation endpoint.
#[test]
fn wait_projection_rejects_wrong_activation_event_type() {
    let agent_id = AgentId::parse("agent-wait").expect("agent id");
    let facts = wait_facts(FactKind::Other);
    let index = Index::new(&agent_id, &facts).expect("observation index");
    let error = match wait_rows(
        &agent_id,
        Some(UnixMicros::new(10)),
        &facts,
        &index,
        &mut Intervals::default(),
    ) {
        Err(error) => error,
        Ok(_) => panic!("wrong activation type must fail"),
    };
    assert!(error.to_string().contains("wrong event type"));
}

/// The performance projection shares compact trace's exact mode, envelope,
/// phase, rejection, cancellation, and registration settlement matrix.
#[test]
fn wait_mode_outcome_matrix_matches_runtime_semantics() {
    use tau_proto::{
        ToolOutputEnvelope as Envelope, ToolSourcePhase as Phase, WaitRejectionReason as Reject,
    };
    let exact = ToolWaitMode::Exact { target: call(9) };
    let completion = |source_call, source_phase, envelope| ToolWaitOutcome::CompletionDelivered {
        source_call,
        source_terminal: id(8),
        source_phase,
        envelope,
    };
    assert!(wait_mode_allows_outcome(
        &exact,
        &settlement(
            false,
            completion(call(9), Phase::Foreground, Envelope::Identity),
        )
    ));
    assert!(!wait_mode_allows_outcome(
        &exact,
        &settlement(
            false,
            completion(
                call(8),
                Phase::Foreground,
                Envelope::OriginalToolCallIdHeader,
            ),
        )
    ));
    assert!(wait_mode_allows_outcome(
        &ToolWaitMode::NextBackground,
        &settlement(
            false,
            completion(
                call(9),
                Phase::Background,
                Envelope::OriginalToolCallIdHeader,
            ),
        )
    ));
    assert!(!wait_mode_allows_outcome(
        &ToolWaitMode::NextBackground,
        &settlement(
            false,
            completion(call(9), Phase::Foreground, Envelope::Identity),
        )
    ));
    assert!(wait_mode_allows_outcome(
        &ToolWaitMode::ActivatingInput {
            effective_timeout_minutes: 5,
        },
        &settlement(true, ToolWaitOutcome::TimedOut)
    ));
    assert!(!wait_mode_allows_outcome(
        &ToolWaitMode::ActivatingInput {
            effective_timeout_minutes: 5,
        },
        &settlement(
            true,
            ToolWaitOutcome::InterruptedByActivation { activation: id(4) },
        )
    ));
    assert!(wait_mode_allows_outcome(
        &ToolWaitMode::InvalidArguments,
        &settlement(
            false,
            ToolWaitOutcome::Rejected {
                reason: Reject::InvalidArguments,
            },
        )
    ));
    assert!(!wait_mode_allows_outcome(
        &ToolWaitMode::InvalidArguments,
        &settlement(
            true,
            ToolWaitOutcome::Rejected {
                reason: Reject::InvalidArguments,
            },
        )
    ));
    assert!(wait_mode_allows_outcome(
        &ToolWaitMode::ExactUnresolved,
        &settlement(
            false,
            ToolWaitOutcome::Rejected {
                reason: Reject::UnknownTarget,
            },
        )
    ));
    assert!(wait_mode_allows_outcome(
        &ToolWaitMode::NextBackground,
        &settlement(
            false,
            ToolWaitOutcome::Rejected {
                reason: Reject::NoBackgroundCandidate,
            },
        )
    ));
    assert!(!wait_mode_allows_outcome(
        &exact,
        &settlement(false, ToolWaitOutcome::Cancelled)
    ));
    assert!(wait_mode_allows_outcome(
        &exact,
        &settlement(true, ToolWaitOutcome::Cancelled)
    ));
    assert!(wait_mode_allows_outcome(
        &ToolWaitMode::ActivatingInput {
            effective_timeout_minutes: 5,
        },
        &settlement(true, ToolWaitOutcome::LifecycleAborted)
    ));
}

/// Performance JSONL resolves background completions from both receipt-only
/// waits and older waits that wrapped the source output.
#[test]
fn next_background_wait_projects_completion_with_either_envelope() {
    let agent_id = AgentId::parse("agent-wait").expect("agent id");
    let source_call = call(1);
    let wait_call = call(2);
    for envelope in [
        tau_proto::ToolOutputEnvelope::Identity,
        tau_proto::ToolOutputEnvelope::OriginalToolCallIdHeader,
    ] {
        let facts = [
            fact(
                1,
                0,
                FactKind::Declaration(vec![(source_call, ToolCallId::from("source-call"))]),
            ),
            fact(
                2,
                1,
                FactKind::Declaration(vec![(wait_call, ToolCallId::from("wait-call"))]),
            ),
            fact(
                3,
                2,
                FactKind::WaitObserved(tau_proto::AgentToolWaitObserved {
                    wait_call,
                    mode: ToolWaitMode::NextBackground,
                }),
            ),
            fact(
                4,
                3,
                FactKind::WaitRegistered(tau_proto::AgentToolWaitRegistered {
                    wait_observation: id(3),
                    wait_call,
                    mode: ToolWaitMode::NextBackground,
                }),
            ),
            classified(8, 3, source_call, 5),
            classified(9, 4, wait_call, 6),
            fact(
                5,
                4,
                FactKind::CanonicalTerminal {
                    call_id: ToolCallId::from("source-call"),
                    phase: Some(ToolSourcePhase::Background),
                },
            ),
            fact(
                6,
                5,
                FactKind::CanonicalTerminal {
                    call_id: ToolCallId::from("wait-call"),
                    phase: Some(ToolSourcePhase::Foreground),
                },
            ),
            fact(
                7,
                6,
                FactKind::WaitSettled(tau_proto::AgentToolWaitSettled {
                    wait_observation: id(3),
                    wait_call,
                    registration: Some(id(4)),
                    wait_terminal: id(6),
                    outcome: ToolWaitOutcome::CompletionDelivered {
                        source_call,
                        source_terminal: id(5),
                        source_phase: ToolSourcePhase::Background,
                        envelope,
                    },
                }),
            ),
        ];
        let index = Index::new(&agent_id, &facts).expect("observation index");
        let rows = wait_rows(
            &agent_id,
            Some(UnixMicros::new(10)),
            &facts,
            &index,
            &mut Intervals::default(),
        )
        .expect("wait rows");
        assert_eq!(rows.len(), 1);
        let row = &rows[0].value;
        assert_eq!(row["mode"], "next_background");
        assert_eq!(row["registration"], "active");
        assert_eq!(row["outcome"], "completion_delivered");
        assert_eq!(row["source_call"], json!(source_call));
        assert_eq!(row["source_terminal"], json!(id(5)));
        assert_eq!(row["source_phase"], "background");
        assert_eq!(row["envelope"], json!(envelope));
        assert_eq!(row["source_resolution"], "resolved");
    }
}

/// Performance JSONL preserves exact-all target and delivered-source request
/// order rather than reducing plural correlation to an unordered set.
#[test]
fn plural_wait_performance_fields_preserve_request_order() {
    let agent_id = AgentId::parse("agent-wait").expect("agent id");
    let wait_call = call(7);
    let targets = vec![call(2), call(1)];
    let sources = vec![
        tau_proto::WaitDeliveredSource {
            source_call: call(2),
            source_terminal: id(4),
            source_phase: ToolSourcePhase::Background,
            envelope: tau_proto::ToolOutputEnvelope::Identity,
        },
        tau_proto::WaitDeliveredSource {
            source_call: call(1),
            source_terminal: id(3),
            source_phase: ToolSourcePhase::Foreground,
            envelope: tau_proto::ToolOutputEnvelope::Identity,
        },
    ];
    let facts = vec![
        fact(
            10,
            0,
            FactKind::Declaration(vec![
                (wait_call, ToolCallId::from("wait-call")),
                (call(2), ToolCallId::from("source-two")),
                (call(1), ToolCallId::from("source-one")),
            ]),
        ),
        fact(
            11,
            1,
            FactKind::WaitObserved(tau_proto::AgentToolWaitObserved {
                wait_call,
                mode: ToolWaitMode::ExactAll {
                    targets: targets.clone(),
                },
            }),
        ),
        classified(12, 1, call(2), 4),
        classified(13, 2, wait_call, 5),
        fact(
            4,
            2,
            FactKind::CanonicalTerminal {
                call_id: ToolCallId::from("source-two"),
                phase: Some(ToolSourcePhase::Background),
            },
        ),
        fact(
            5,
            3,
            FactKind::CanonicalTerminal {
                call_id: ToolCallId::from("wait-call"),
                phase: Some(ToolSourcePhase::Foreground),
            },
        ),
        fact(
            6,
            4,
            FactKind::WaitSettled(tau_proto::AgentToolWaitSettled {
                wait_observation: id(11),
                wait_call,
                registration: None,
                wait_terminal: id(5),
                outcome: ToolWaitOutcome::CompletionsDelivered {
                    sources: sources.clone(),
                },
            }),
        ),
    ];
    let index = Index::new(&agent_id, &facts).expect("observation index");
    let rows = wait_rows(
        &agent_id,
        Some(UnixMicros::new(10)),
        &facts,
        &index,
        &mut Intervals::default(),
    )
    .expect("wait rows");
    let row = rows[0].value.as_object().expect("wait row");
    assert_eq!(row["mode"], json!("exact_all"));
    assert_eq!(
        row["target_calls"],
        serde_json::to_value(targets).expect("targets serialize")
    );
    assert_eq!(row["outcome"], json!("completions_delivered"));
    let projected = row["sources"].as_array().expect("sources array");
    assert_eq!(projected.len(), 2);
    assert_eq!(projected[0]["source_call"], json!(sources[0].source_call));
    assert_eq!(
        projected[0]["source_terminal"],
        json!(sources[0].source_terminal)
    );
    assert_eq!(projected[0]["source_phase"], json!(sources[0].source_phase));
    assert_eq!(projected[0]["envelope"], json!(sources[0].envelope));
    assert_eq!(projected[0]["source_resolution"], "resolved");
    assert_eq!(projected[1]["source_call"], json!(sources[1].source_call));
    assert_eq!(
        projected[1]["source_terminal"],
        json!(sources[1].source_terminal)
    );
    assert_eq!(projected[1]["source_phase"], json!(sources[1].source_phase));
    assert_eq!(projected[1]["envelope"], json!(sources[1].envelope));
    assert_eq!(projected[1]["source_resolution"], "source_not_selected");
}

/// A missing single completion endpoint preserves its durable delivery outcome
/// and reference while making the absent local evidence explicit.
#[test]
fn wait_projection_marks_missing_completion_source_not_selected() {
    let agent_id = AgentId::parse("agent-wait").expect("agent id");
    let wait_call = call(1);
    let source_call = call(9);
    let facts = vec![
        fact(
            1,
            0,
            FactKind::Declaration(vec![
                (wait_call, ToolCallId::from("wait-call")),
                (source_call, ToolCallId::from("source-call")),
            ]),
        ),
        fact(
            2,
            1,
            FactKind::WaitObserved(tau_proto::AgentToolWaitObserved {
                wait_call,
                mode: ToolWaitMode::Exact {
                    target: source_call,
                },
            }),
        ),
        fact(
            5,
            2,
            FactKind::CanonicalTerminal {
                call_id: ToolCallId::from("wait-call"),
                phase: Some(ToolSourcePhase::Foreground),
            },
        ),
        fact(
            6,
            3,
            FactKind::WaitSettled(tau_proto::AgentToolWaitSettled {
                wait_observation: id(2),
                wait_call,
                registration: None,
                wait_terminal: id(5),
                outcome: ToolWaitOutcome::CompletionDelivered {
                    source_call,
                    source_terminal: id(8),
                    source_phase: ToolSourcePhase::Foreground,
                    envelope: tau_proto::ToolOutputEnvelope::Identity,
                },
            }),
        ),
    ];
    let index = Index::new(&agent_id, &facts).expect("observation index");
    let rows = wait_rows(
        &agent_id,
        Some(UnixMicros::new(10)),
        &facts,
        &index,
        &mut Intervals::default(),
    )
    .expect("wait rows");
    let row = rows[0].value.as_object().expect("wait row");
    assert_eq!(row["outcome"], "completion_delivered");
    assert_eq!(row["source_call"], json!(source_call));
    assert_eq!(row["source_terminal"], json!(id(8)));
    assert_eq!(row["source_resolution"], "source_not_selected");
    assert!(!row.contains_key("completion_to_delivery_us"));
}

/// A selected completion endpoint remains resolved even when clock regression
/// makes its delivery interval unavailable.
#[test]
fn wait_projection_resolves_source_without_qualified_timing() {
    let agent_id = AgentId::parse("agent-wait").expect("agent id");
    let wait_call = call(1);
    let source_call = call(9);
    let mut source_terminal = fact(
        8,
        2,
        FactKind::CanonicalTerminal {
            call_id: ToolCallId::from("source-call"),
            phase: Some(ToolSourcePhase::Foreground),
        },
    );
    source_terminal.clock_regressions = 1;
    let facts = vec![
        fact(
            1,
            0,
            FactKind::Declaration(vec![
                (wait_call, ToolCallId::from("wait-call")),
                (source_call, ToolCallId::from("source-call")),
            ]),
        ),
        fact(
            2,
            1,
            FactKind::WaitObserved(tau_proto::AgentToolWaitObserved {
                wait_call,
                mode: ToolWaitMode::Exact {
                    target: source_call,
                },
            }),
        ),
        classified(10, 1, source_call, 8),
        classified(11, 2, wait_call, 5),
        source_terminal,
        fact(
            5,
            3,
            FactKind::CanonicalTerminal {
                call_id: ToolCallId::from("wait-call"),
                phase: Some(ToolSourcePhase::Foreground),
            },
        ),
        fact(
            6,
            4,
            FactKind::WaitSettled(tau_proto::AgentToolWaitSettled {
                wait_observation: id(2),
                wait_call,
                registration: None,
                wait_terminal: id(5),
                outcome: ToolWaitOutcome::CompletionDelivered {
                    source_call,
                    source_terminal: id(8),
                    source_phase: ToolSourcePhase::Foreground,
                    envelope: tau_proto::ToolOutputEnvelope::Identity,
                },
            }),
        ),
    ];
    let index = Index::new(&agent_id, &facts).expect("observation index");
    let rows = wait_rows(
        &agent_id,
        Some(UnixMicros::new(10)),
        &facts,
        &index,
        &mut Intervals::default(),
    )
    .expect("wait rows");
    let row = rows[0].value.as_object().expect("wait row");
    assert_eq!(row["outcome"], "completion_delivered");
    assert_eq!(row["source_resolution"], "resolved");
    assert!(!row.contains_key("completion_to_delivery_us"));
}

/// Matched outer-turn boundaries expose only durable identifiers, status,
/// decision presence, and qualified timing.
#[test]
fn outer_turn_projection_has_exact_content_free_keys() {
    let agent_id = AgentId::parse("agent-turn").expect("agent id");
    let outer_turn_id = AgentOuterTurnId::parse("ot-prompt-turn-1").expect("turn id");
    let prompt_id = AgentPromptId::parse("prompt-turn").expect("prompt id");
    let facts = vec![
        fact(
            1,
            0,
            FactKind::OuterStarted {
                outer_turn_id: outer_turn_id.clone(),
                agent_prompt_id: prompt_id,
            },
        ),
        fact(
            2,
            1,
            FactKind::OuterFinished {
                outer_turn_id,
                automatic_compaction_decision_present: true,
            },
        ),
    ];
    let rows = outer_turn_rows(&agent_id, Some(UnixMicros::new(10)), &facts).expect("turn rows");
    let row = rows[0].value.as_object().expect("turn row");
    assert_eq!(row["status"], "settled");
    assert_eq!(
        row.keys()
            .map(String::as_str)
            .collect::<std::collections::BTreeSet<_>>(),
        std::collections::BTreeSet::from([
            "record_type",
            "agent_id",
            "journal_seq",
            "started_at_us",
            "outer_turn_id",
            "agent_prompt_id",
            "status",
            "terminal_journal_seq",
            "terminal_at_us",
            "recorded_at_wall_elapsed_us",
            "automatic_compaction_decision_present",
        ])
    );
}

/// Count overlapping dispatches independently; neither the background phase
/// nor an active wait adds a second charge. A clock cut invalidates only the
/// intervals crossing it.
#[test]
fn overlapping_tool_and_wait_coverage() {
    let agent = AgentId::parse("agent-overlap").expect("agent");
    let mut facts = wait_facts(FactKind::Activation(
        tau_proto::ActivationKind::WatchNotification,
    ));
    for (base, start, end) in [(10, 1, 5), (20, 2, 4)] {
        let call = call(base);
        let call_id = ToolCallId::from(format!("tool-{base}"));
        facts.extend([
            fact(
                base,
                0,
                FactKind::Declaration(vec![(call, call_id.clone())]),
            ),
            fact(
                base + 1,
                start,
                FactKind::Dispatch(tau_proto::AgentToolDispatchObserved { call }),
            ),
            fact(
                base + 2,
                3,
                FactKind::Backgrounded(tau_proto::AgentToolBackgroundedObserved { call }),
            ),
            fact(
                base + 3,
                end,
                FactKind::CanonicalTerminal {
                    call_id,
                    phase: None,
                },
            ),
            fact(
                base + 4,
                6,
                FactKind::TerminalClassified(tau_proto::AgentToolTerminalClassified {
                    call,
                    terminal: id(base + 3),
                    cause: tau_proto::ToolTerminalCause::Completed,
                }),
            ),
        ]);
    }
    facts.sort_by_key(|fact| fact.seq.get());
    for (cut, expected, measured) in [(false, 6, 2), (true, 2, 1)] {
        if cut {
            for fact in &mut facts {
                if fact.seq.get() >= 5 {
                    fact.clock_regressions = 1;
                }
            }
        }
        let index = Index::new(&agent, &facts).expect("index");
        let mut tools = Intervals::default();
        let mut waits = Intervals::default();
        tool_rows(&agent, None, &facts, &index, &mut tools).expect("tools");
        wait_rows(&agent, None, &facts, &index, &mut waits).expect("waits");
        assert_eq!(
            serde_json::to_value(tools).expect("tool summary"),
            json!({"occurrences":2,"elapsed_reported":measured,"recorded_at_wall_elapsed_sum_us":expected})
        );
        assert_eq!(
            serde_json::to_value(waits).expect("wait summary")["recorded_at_wall_elapsed_sum_us"],
            2
        );
    }
}

/// Open dispatch and outer-turn boundaries remain explicit incomplete rows
/// without inventing a terminal, cause, or timing endpoint.
#[test]
fn incomplete_tool_and_outer_turn_rows_are_exact() {
    let agent_id = AgentId::parse("agent-incomplete").expect("agent id");
    let tool_call = call(1);
    let outer_turn_id = AgentOuterTurnId::parse("ot-incomplete").expect("turn id");
    let facts = vec![
        fact(
            1,
            0,
            FactKind::Declaration(vec![(tool_call, ToolCallId::from("incomplete-call"))]),
        ),
        fact(
            2,
            1,
            FactKind::Dispatch(tau_proto::AgentToolDispatchObserved { call: tool_call }),
        ),
        fact(
            3,
            2,
            FactKind::OuterStarted {
                outer_turn_id: outer_turn_id.clone(),
                agent_prompt_id: AgentPromptId::parse("prompt-incomplete").expect("prompt id"),
            },
        ),
    ];
    let index = Index::new(&agent_id, &facts).expect("observation index");
    let mut tools = Intervals::default();
    let tool = tool_rows(
        &agent_id,
        Some(UnixMicros::new(10)),
        &facts,
        &index,
        &mut tools,
    )
    .expect("tool rows")
    .remove(0)
    .value;
    assert_eq!(tool["status"], "incomplete");
    assert_eq!(
        serde_json::to_value(tools).expect("coverage"),
        json!({"occurrences":1,"elapsed_reported":0})
    );
    assert!(tool.get("cause").is_none());
    assert!(tool.get("terminal_journal_seq").is_none());
    assert_eq!(
        tool.as_object()
            .expect("tool object")
            .keys()
            .map(String::as_str)
            .collect::<std::collections::BTreeSet<_>>(),
        std::collections::BTreeSet::from([
            "record_type",
            "agent_id",
            "call",
            "journal_seq",
            "dispatch_at_us",
            "status",
        ])
    );

    let outer = outer_turn_rows(&agent_id, Some(UnixMicros::new(10)), &facts)
        .expect("outer rows")
        .remove(0)
        .value;
    assert_eq!(outer["status"], "incomplete");
    assert!(outer.get("terminal_journal_seq").is_none());
    assert!(outer.get("automatic_compaction_decision_present").is_none());
}

/// Successful standalone transactions keep multiple attempts exactly once and
/// expose no provider endpoint, transport, or payload metadata.
#[test]
fn standalone_success_preserves_multi_attempt_accounting_without_backend() {
    let agent_id = AgentId::parse("agent-compact").expect("agent id");
    let transaction_id = CompactionTransactionId::parse("tx-success").expect("transaction id");
    let prompt_id = AgentPromptId::parse("prompt-compact").expect("prompt id");
    let attempt = |logical_attempt| AttemptData {
        prompt_id: prompt_id.clone(),
        logical_attempt: ProviderAttempt::new(logical_attempt).expect("attempt"),
        transaction_id: transaction_id.clone(),
        model: "provider/private-model".parse().expect("model"),
        usage: AttemptUsage::Unknown,
        cost: None,
        output: tau_proto::StandaloneExecutionOutput::Accepted,
    };
    let facts = vec![
        fact(
            1,
            0,
            FactKind::StandaloneStarted {
                transaction_id: transaction_id.clone(),
                compact_prompt_id: prompt_id.clone(),
                trigger: "manual",
            },
        ),
        fact(2, 1, FactKind::StandaloneAccounted(attempt(1))),
        fact(3, 2, FactKind::StandaloneAccounted(attempt(2))),
        fact(4, 3, FactKind::StandaloneSucceeded(transaction_id.clone())),
    ];
    let row = standalone_rows(
        &agent_id,
        Some(UnixMicros::new(10)),
        &facts,
        &mut Intervals::default(),
    )
    .expect("standalone rows")
    .remove(0)
    .value;
    assert_eq!(row["status"], "succeeded");
    assert_eq!(row["attempt_count"], 2);
    assert_eq!(row["attempts"][0]["logical_attempt"], 1);
    assert_eq!(row["attempts"][1]["logical_attempt"], 2);
    assert!(!row.to_string().contains("base_url"));
    assert!(!row.to_string().contains("transport"));
}

/// Distillation drops model attribution, cache observations, and cache ceilings
/// before the performance fact is retained.
#[test]
fn standalone_usage_distillation_discards_excluded_metadata() {
    let private_model: tau_proto::ModelId = "provider/private-model".parse().expect("model");
    let usage = tau_proto::ProviderTokenUsage {
        model: Some(private_model),
        prompt_sent_tokens: 10,
        prompt_cached_tokens: 20,
        prompt_cache_read_ceiling_tokens: Some(999),
        cache: Some(Box::new(tau_proto::ProviderCacheUsage {
            read_tokens: Some(123),
            write_tokens: Some(456),
            ..Default::default()
        })),
        response_received_tokens: 7,
    };

    let distilled = AttemptUsage::from(StandaloneExecutionUsage::Known(usage));
    assert!(matches!(
        distilled,
        AttemptUsage::Known {
            prompt_sent_tokens: 10,
            prompt_cached_tokens: 10,
            response_received_tokens: 7,
        }
    ));
}

fn project_wait(facts: &[Fact]) -> Result<(Value, Value), InspectError> {
    let agent = AgentId::parse("agent-wait").expect("agent id");
    let index = Index::new(&agent, facts)?;
    let mut summary = Intervals::default();
    let mut rows = wait_rows(
        &agent,
        Some(UnixMicros::new(10)),
        facts,
        &index,
        &mut summary,
    )?;
    assert_eq!(rows.len(), 1);
    Ok((rows.pop().expect("wait row").value, json!(summary)))
}

fn partial_wait() -> Vec<Fact> {
    let mut facts = wait_facts(FactKind::Activation(tau_proto::ActivationKind::VisibleUser));
    facts.retain(|f| f.observation_id != id(2));
    facts
}

#[test]
fn omitted_wait_observation_keeps_active_and_settlement_only_rows() {
    let mut facts = partial_wait();
    let (row, summary) = project_wait(&facts).expect("registered wait");
    assert_eq!(row["mode"], "activating_input");
    assert_eq!(row["journal_seq"], 2);
    assert!(row.get("observed_at_us").is_none());
    assert_eq!(row["active_wait_us"], 2);
    assert_eq!(summary["occurrences"], 1);
    facts.retain(|f| f.observation_id != id(3));
    let (row, _) = project_wait(&facts).expect("settlement only");
    assert_eq!(row["mode"], "unknown");
    assert_eq!(row["registration"], "unresolved");
    assert_eq!(row["journal_seq"], 5);
    assert!(row.get("observed_at_us").is_none());
    facts.push(fact(2, 6, FactKind::Other));
    assert!(project_wait(&facts).is_err());

    let mut facts = partial_wait();
    facts.truncate(2);
    let (row, summary) = project_wait(&facts).expect("open registration");
    assert_eq!(row["outcome"], "incomplete");
    assert_eq!(row["registration"], "active");
    assert_eq!(summary["occurrences"], 1);
}

#[test]
fn selected_registration_cannot_disappear_or_change_at_settlement() {
    for registration in [None, Some(id(99))] {
        let mut facts = partial_wait();
        let FactKind::WaitSettled(s) = &mut facts.last_mut().expect("wait settlement").kind else {
            unreachable!()
        };
        s.registration = registration;
        assert!(project_wait(&facts).is_err());
    }
}

fn completion_wait() -> Vec<Fact> {
    let mut facts = vec![
        fact(1, 0, FactKind::Declaration(vec![(call(1), "wait".into())])),
        fact(
            2,
            1,
            FactKind::WaitObserved(tau_proto::AgentToolWaitObserved {
                wait_call: call(1),
                mode: ToolWaitMode::Exact { target: call(9) },
            }),
        ),
        fact(
            9,
            2,
            FactKind::Declaration(vec![(call(9), "shared".into())]),
        ),
        fact(
            10,
            3,
            FactKind::Dispatch(tau_proto::AgentToolDispatchObserved { call: call(9) }),
        ),
        fact(
            11,
            4,
            FactKind::Backgrounded(tau_proto::AgentToolBackgroundedObserved { call: call(9) }),
        ),
        classified(12, 5, call(9), 13),
        fact(
            13,
            6,
            FactKind::CanonicalTerminal {
                call_id: "shared".into(),
                phase: None,
            },
        ),
        classified(4, 7, call(1), 5),
        fact(
            5,
            8,
            FactKind::CanonicalTerminal {
                call_id: "wait".into(),
                phase: None,
            },
        ),
        fact(
            6,
            9,
            FactKind::WaitSettled(settlement(
                false,
                ToolWaitOutcome::CompletionDelivered {
                    source_call: call(9),
                    source_terminal: id(13),
                    source_phase: ToolSourcePhase::Background,
                    envelope: tau_proto::ToolOutputEnvelope::Identity,
                },
            )),
        ),
    ];
    let FactKind::TerminalClassified(c) = &mut facts[5].kind else {
        unreachable!()
    };
    c.cause = tau_proto::ToolTerminalCause::Cancellation { request: id(14) };
    facts
}

/// An absent (including foreign) request cannot confer ownership, even
/// when the terminal itself was selected. A later local replacement wins.
#[test]
fn missing_request_does_not_own_terminal_or_collide_with_replacement() {
    let agent = AgentId::parse("agent-wait").expect("agent id");
    for replacement in [false, true] {
        let mut facts = completion_wait();
        if replacement {
            facts.push(classified(15, 10, call(9), 16));
            facts.push(fact(
                16,
                11,
                FactKind::CanonicalTerminal {
                    call_id: "shared".into(),
                    phase: None,
                },
            ));
        }
        facts.push(classified(17, 12, call(9), 18));
        let index = Index::new(&agent, &facts).expect("classification index");
        let rows = tool_rows(
            &agent,
            Some(UnixMicros::new(10)),
            &facts,
            &index,
            &mut Intervals::default(),
        )
        .expect("tool rows");
        let row = &rows[0].value;
        if replacement {
            assert_eq!(row["status"], "completed");
            assert_eq!(row["terminal_journal_seq"], 11);
            assert_eq!(row["cause"]["kind"], "completed");
        } else {
            assert_eq!(row["status"], "source_not_selected");
            assert_eq!(row["cause"]["kind"], "cancellation");
            for field in [
                "terminal_journal_seq",
                "terminal_at_us",
                "dispatch_to_terminal_us",
                "backgrounded_to_terminal_us",
            ] {
                assert!(row.get(field).is_none());
            }
        }
        let (wait, _) = project_wait(&facts).expect("wait rows");
        assert_eq!(wait["source_resolution"], "source_not_selected");
        assert!(wait.get("completion_to_delivery_us").is_none());
    }
}

#[test]
fn orphan_and_undispatched_classifications_validate_selected_endpoints() {
    for kind in [
        FactKind::Other,
        FactKind::Cancellation(tau_proto::AgentToolCancellationRequested {
            cancel_call: call(1),
            target_call: call(1),
        }),
    ] {
        let mut facts = completion_wait();
        facts.retain(|f| ![id(10), id(13)].contains(&f.observation_id));
        facts.push(fact(14, 10, kind));
        assert!(project_wait(&facts).is_err());
    }
    let mut facts = completion_wait();
    facts[6].kind = FactKind::Other;
    facts.retain(|f| f.observation_id != id(10));
    assert!(project_wait(&facts).is_err());
}

#[test]
fn wait_terminal_and_source_require_unambiguous_generations() {
    for (declaration, terminal, name) in [(9, 13, "shared"), (1, 5, "wait")] {
        let mut facts = completion_wait();
        facts.retain(|f| ![id(12), id(4)].contains(&f.observation_id));
        let (row, _) = project_wait(&facts).expect("unclassified terminals");
        assert!(row.get("terminal_journal_seq").is_none());
        assert_eq!(row["source_resolution"], "source_not_selected");
        facts.push(fact(
            15,
            10,
            FactKind::Declaration(vec![(call(15), name.into())]),
        ));
        facts.push(classified(16, 11, call(15), terminal));
        assert!(project_wait(&facts).is_err());
        facts.push(classified(17, 12, call(declaration), terminal));
        assert!(project_wait(&facts).is_err());
        facts.pop();
        facts.push(classified(17, 12, call(15), 18));
        facts.push(fact(
            18,
            13,
            FactKind::CanonicalTerminal {
                call_id: name.into(),
                phase: None,
            },
        ));
        facts.retain(|f| f.observation_id != id(6));
        let agent = AgentId::parse("agent-wait").expect("agent id");
        assert!(Index::new(&agent, &facts).is_err());
    }
}

#[test]
fn missing_target_degrades_without_hiding_selected_contradictions() {
    let mut facts = completion_wait();
    facts.retain(|f| f.observation_id != id(9));
    let (row, _) = project_wait(&facts).expect("partial wait");
    assert_eq!(row["mode"], "exact_unresolved");
    assert_eq!(row["source_resolution"], "source_not_selected");
    facts.push(fact(9, 10, FactKind::Other));
    assert!(project_wait(&facts).is_err());
}

#[test]
fn later_source_at_equal_wall_time_has_no_delivery_interval() {
    let mut facts = partial_wait();
    let activation = facts
        .iter_mut()
        .find(|f| f.observation_id == id(4))
        .expect("activation");
    activation.seq = PersistedAgentEventSeq::new(7);
    activation.at = UnixMicros::new(14);
    let (row, _) = project_wait(&facts).expect("late activation");
    assert_eq!(row["source_resolution"], "resolved");
    assert!(row.get("activation_to_wait_terminal_us").is_none());
}

#[test]
fn restart_repair_supersedes_uncommitted_terminal() {
    let agent = AgentId::parse("agent-repair").expect("agent id");
    let mut repair = classified(4, 3, call(1), 5);
    let FactKind::TerminalClassified(value) = &mut repair.kind else {
        unreachable!()
    };
    value.cause = tau_proto::ToolTerminalCause::RestartRepair;
    let facts = [
        fact(1, 0, FactKind::Declaration(vec![(call(1), "tool".into())])),
        fact(
            2,
            1,
            FactKind::Dispatch(tau_proto::AgentToolDispatchObserved { call: call(1) }),
        ),
        classified(3, 2, call(1), 99),
        repair,
        fact(
            5,
            4,
            FactKind::CanonicalTerminal {
                call_id: "tool".into(),
                phase: None,
            },
        ),
    ];
    let index = Index::new(&agent, &facts).expect("orphan before repair");
    let rows =
        tool_rows(&agent, None, &facts, &index, &mut Intervals::default()).expect("tool rows");
    let row = &rows[0].value;
    assert_eq!(row["status"], "completed");
    assert_eq!(row["cause"]["kind"], "restart_repair");
    assert_eq!(row["dispatch_to_terminal_us"], 3);
}
