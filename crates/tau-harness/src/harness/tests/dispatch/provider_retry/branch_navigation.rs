//! Branch ownership before a message checkpoint commits.

use tau_proto::AgentHead::{self, Node, Root};
use tau_proto::ProviderAttemptAdmissionStage::{Prepared, Ready};

use super::*;

fn head(h: &Harness, cid: &AgentId) -> AgentHead {
    h.agent_runtime.agent_registry.agents[cid]
        .identity
        .head
        .map_or(Root, Node)
}

fn navigate(h: &mut Harness, cid: &AgentId, head: AgentHead) {
    h.handle_ui_navigate_tree(
        crate::harness::harness_connection_id(),
        tau_proto::UiNavigateTree {
            session_id: h.session_runtime.current_session_id.clone(),
            target_agent_id: Some(durable_agent_id_for_conversation(h, cid)),
            target: match head {
                Root => tau_proto::UiTreeNavigationTarget::Root,
                Node(id) => tau_proto::UiTreeNavigationTarget::Node(id),
            },
        },
    )
    .expect("navigate");
}

#[test]
fn provider_retry_branch_change_retires_unclaimed_successor() {
    for site in [FailureSite::Initial, FailureSite::OutputLength] {
        for delayed in [false, true] {
            let temp = TempDir::new().expect("temp");
            let (mut h, cid, failed) = parked_retry_fixture_for(temp.path(), site);
            let retry = &h.prompt_coordination.provider_admission.retries[&cid];
            let due = retry.due;
            let reserved = retry.failed.retry.successor_agent_prompt_id.clone();
            let before = checkpoints(&h).len();
            if delayed {
                connect_test_tool(&mut h, "terminal");
                h.handle_extension_event(
                    "terminal",
                    TestProtocolItem::Message(TestMessage::Intercept(Intercept {
                        selectors: vec![EventSelector::Exact(
                            tau_proto::EventName::AGENT_PROMPT_TERMINATED,
                        )],
                        priority: InterceptionPriority::new(0),
                    })),
                )
                .expect("intercept terminal");
            }
            let id = durable_agent_id_for_conversation(&h, &cid);
            assert!(h.agent_watch_provider_status_summary(id.as_str()).is_some());
            navigate(&mut h, &cid, Root);
            assert!(h.agent_watch_provider_status_summary(id.as_str()).is_none());
            h.submit_user_prompt(test_session_id("s1"), "new branch".into())
                .expect("submit");
            if delayed {
                assert!(h.runtime_io.publication.pending_intercept.is_some());
                h.handle_extension_event(
                    "terminal",
                    TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
                        action: InterceptAction::Pass(None),
                    })),
                )
                .expect("pass terminal");
            }
            assert_eq!(checkpoints(&h).len(), before + 1);
            assert_ne!(
                read_nth_prompt_created(&h, before).agent_prompt_id,
                reserved
            );
            let state = &h.prompt_coordination.provider_admission;
            assert!(!state.retries.contains_key(&cid));
            assert!(!state.pending.contains_key(&cid));
            assert!(state.deadlines.is_empty());
            h.process_provider_retry_deadlines(due);
            assert_eq!(
                event_log_count(&h, |e| matches!(e, Event::AgentPromptCreated(_))),
                before + 1
            );
            assert_eq!(
                event_log_count(
                    &h,
                    |e| matches!(e, Event::AgentPromptTerminated(t) if t.agent_prompt_id == failed && t.reason == tau_proto::AgentPromptTerminationReason::Canceled)
                ),
                1
            );
            assert_eq!(
                event_log_count(&h, |e| matches!(e, Event::UiCancelPrompt(_))),
                0
            );
            h.shutdown().expect("shutdown");
        }
    }
}

#[test]
fn navigation_preserves_retry_on_owning_branch() {
    let temp = TempDir::new().expect("temp");
    let (mut h, cid, _) = parked_retry_fixture(temp.path());
    let reserved = h.prompt_coordination.provider_admission.retries[&cid]
        .failed
        .retry
        .successor_agent_prompt_id
        .clone();
    let original = head(&h, &cid);
    navigate(&mut h, &cid, original);
    append_user_message_via_event(&mut h, "s1", "new input");
    let descendant = head(&h, &cid);
    assert_ne!(original, descendant);
    navigate(&mut h, &cid, original);
    navigate(&mut h, &cid, descendant);
    make_retry_due(&mut h, &cid);
    assert_eq!(read_nth_prompt_created(&h, 1).agent_prompt_id, reserved);
    h.shutdown().expect("shutdown");
}

#[test]
fn failure_after_navigation_retires_retry_before_return_to_original_branch() {
    let temp = TempDir::new().expect("temp");
    let (mut h, cid, prompt) = active_attempt_fixture(temp.path(), FailureSite::Initial);
    let id = durable_agent_id_for_conversation(&h, &cid);
    let original = head(&h, &cid);
    h.publish_for_agent(
        &cid,
        Event::AgentUserMessageInjected(tau_proto::AgentUserMessageInjected {
            agent_id: id.clone(),
            discovery_context: None,
            text: "deferred".into(),
            inference_activation: false,
            message_class: tau_proto::PromptMessageClass::Internal,
        }),
    );
    let seq = h
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(id.as_str())
        .expect("journal")
        .iter()
        .rev()
        .find(
            |r| matches!(&r.event, Event::AgentUserMessageInjected(msg) if msg.text == "deferred"),
        )
        .expect("injected")
        .seq;
    assert!(
        h.session_runtime
            .agent_store
            .agent(id.as_str())
            .expect("agent")
            .node_for_durable_event_seq(seq)
            .is_none()
    );
    navigate(&mut h, &cid, Root);
    fail_transport(&mut h, id.clone(), &prompt);
    assert_eq!(head(&h, &cid), Root);
    let tree = h
        .session_runtime
        .agent_store
        .agent(id.as_str())
        .expect("agent");
    let tail = Node(
        tree.node_for_durable_event_seq(seq)
            .expect("released input"),
    );
    assert!(tree.is_ancestor_head(original, tail));
    assert!(
        !h.prompt_coordination
            .provider_admission
            .retries
            .contains_key(&cid)
    );
    assert_eq!(
        event_log_count(
            &h,
            |e| matches!(e, Event::ProviderResponseUpdated(u) if u.status.as_ref().is_some_and(|s| s.retry.is_some()))
        ),
        0
    );
    let records = h
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(id.as_str())
        .expect("journal");
    let cold = tau_core::AgentTree::from_events(id.clone(), &records);
    assert_eq!(cold.head(), None);
    assert_eq!(cold.node_for_durable_event_seq(seq), tail.as_option());
    navigate(&mut h, &cid, tail);
    assert_eq!(
        event_log_count(
            &h,
            |e| matches!(e, Event::AgentPromptTerminated(t) if t.agent_prompt_id == prompt)
        ),
        1
    );
    let mut restored = crash_and_restart(h, temp.path(), &id);
    let tree = restored
        .session_runtime
        .agent_store
        .agent(id.as_str())
        .expect("restored");
    assert_eq!(tree.node_for_durable_event_seq(seq), tail.as_option());
    assert_eq!(tree.head(), tail.as_option());
    assert!(tree.pending_inference_retry().is_none());
    assert_eq!(
        event_log_count(&restored, |e| matches!(e, Event::AgentPromptCreated(_))),
        0
    );
    restored.shutdown().expect("shutdown");
}

fn wake(h: &mut Harness, cid: &AgentId, name: &str) -> AgentHead {
    h.publish_for_agent(
        cid,
        Event::AgentMessageReceived(tau_proto::AgentMessageReceived {
            delivery_delay: None,
            peer_address: None,
            intended_recipient: None,
            route_request: None,
            peer_review: None,
            message_id: tau_proto::AgentMessageId::parse(name).expect("message id"),
            sender_id: crate::parse_agent_id("manager"),
            sender_session_id: None,
            cli_origin: None,
            recipient_id: durable_agent_id_for_conversation(h, cid),
            kind: tau_proto::AgentMessageKind::Message,
            watch_provider_status: None,
            watch_work_status: None,
            watch_long_wait: None,
            watch_lifecycle: None,
            sender_notice: None,
            recipient_notice: None,
            message: name.to_owned().into(),
        }),
    );
    let wake = h.agent_runtime.agent_registry.agents[cid]
        .dispatch
        .pending_message_wakes
        .back()
        .expect("pending wake");
    Node(wake.node_id.expect("wake node"))
}

// Finish a turn on B so its next wake's cut cannot be confused with Root.
fn sibling(h: &mut Harness, cid: &AgentId, owed: bool) -> (AgentHead, AgentHead) {
    let id = durable_agent_id_for_conversation(h, cid);
    h.dispatch_prompt_for_agent(cid, PendingPrompt::user("initial".into()))
        .expect("initial prompt");
    h.handle_provider_response_finished(provider_text_response(
        &read_nth_prompt_created(h, 0).agent_prompt_id,
        id.clone(),
        "done",
    ))
    .expect("completed sibling");
    let cut = head(h, cid);
    let target = if owed {
        set_test_agent_context_wait(h, id.clone(), [crate::test_connection_id("context")].into());
        wake(h, cid, "branch-b")
    } else {
        cut
    };
    navigate(h, cid, Root);
    assert_eq!(head(h, cid), Root);
    if owed {
        finish_test_agent_context_wait(h, &id);
    }
    (target, cut)
}

fn checkpoints(h: &Harness) -> Vec<tau_proto::AgentInferenceDispatchStarted> {
    event_log_events(h)
        .into_iter()
        .filter_map(|e| match e {
            Event::AgentInferenceDispatchStarted(start) => Some(start),
            _ => None,
        })
        .collect()
}

fn assert_dispatch(h: &Harness, index: usize, through: AgentHead, cut: AgentHead) -> AgentPromptId {
    let starts = checkpoints(h);
    assert_eq!(starts.len(), index + 1);
    let start = &starts[index];
    assert_eq!(
        before_discovery_head(h, &start.agent_id, start.through),
        through
    );
    assert_eq!(start.activation_cut, cut);
    start.agent_prompt_id.clone()
}

fn assert_only_wake(h: &Harness, cid: &AgentId, expected: AgentHead) {
    let wakes = &h.agent_runtime.agent_registry.agents[cid]
        .dispatch
        .pending_message_wakes;
    assert_eq!(wakes.len(), 1);
    assert_eq!(wakes[0].node_id.map(Node), Some(expected));
}

fn admission_provider(h: &mut Harness) -> (tau_proto::ConnectionId, Arc<Mutex<Vec<RoutedFrame>>>) {
    let frames = connect_ready_configured_extension(
        h,
        "retry-provider",
        "retry-provider",
        tau_proto::ClientKind::Provider,
    );
    let source = crate::test_connection_id("retry-provider");
    h.extensions
        .entries
        .get_mut(&source)
        .expect("provider")
        .peer_capabilities
        .insert(tau_proto::PeerCapability::ProviderAttemptAdmission);
    h.provider_runtime
        .model_routes
        .insert("test/model".into(), source.clone());
    (source, frames)
}

#[test]
fn navigation_releases_initial_preparation_without_lending_its_cut_to_sibling() {
    for prepared in [false, true] {
        for (owed, disjoint) in [(false, false), (true, false), (true, true)] {
            let temp = TempDir::new().expect("temp");
            let mut h = quiet_provider_harness(temp.path()).expect("harness");
            let cid = ensure_test_user_agent(&mut h);
            let (b, cut_b) = sibling(&mut h, &cid, owed);
            if disjoint {
                h.publish_for_agent(
                    &cid,
                    Event::AgentUserMessageInjected(tau_proto::AgentUserMessageInjected {
                        agent_id: durable_agent_id_for_conversation(&h, &cid),
                        discovery_context: None,
                        text: "A parent".into(),
                        inference_activation: false,
                        message_class: tau_proto::PromptMessageClass::Internal,
                    }),
                );
            }
            let cut_a = head(&h, &cid);
            assert_eq!(cut_a != Root, disjoint);
            let (source, frames) = admission_provider(&mut h);
            let request = |h: &Harness| {
                h.prompt_coordination.provider_admission.pending[&cid]
                    .request
                    .clone()
            };
            let grant = |h: &mut Harness, req: &tau_proto::ProviderAttemptPreparation| {
                for stage in [Prepared, Ready] {
                    report_admission(h, &source, req, 1, stage);
                }
            };
            let a = wake(&mut h, &cid, "branch-a");
            let old = request(&h);
            h.handle_extension_event_inner(
                &source,
                Event::ProviderProfileEpochReported(tau_proto::ProviderProfileEpochReport {
                    provider: old.model.provider.clone(),
                    profile_epoch: 1,
                }),
            )
            .expect("profile");
            if prepared {
                report_admission(&mut h, &source, &old, 1, Prepared);
            }
            navigate(&mut h, &cid, b);
            assert!(frames.lock().expect("frames").iter().any(|frame| {
                matches!(
                    peel_inner_event(&frame.frame),
                    Some(Event::AgentProviderAttemptReleaseRequested(r))
                        if r.admission_id == old.admission_id
                )
            }));
            let next = owed.then(|| request(&h));
            grant(&mut h, &old);
            assert_eq!(checkpoints(&h).len(), 1);
            let executions = || {
                frames
                    .lock()
                    .expect("frames")
                    .iter()
                    .filter_map(|frame| match peel_inner_event(&frame.frame) {
                        Some(Event::AgentProviderAttemptExecuteRequested(e)) => {
                            Some(e.admission_id.clone())
                        }
                        _ => None,
                    })
                    .collect::<Vec<_>>()
            };
            assert!(executions().is_empty());
            let mut expected = Vec::new();
            if let Some(next) = next {
                assert_ne!(old.admission_id, next.admission_id);
                grant(&mut h, &next);
                expected.push(next.admission_id);
                assert_eq!(executions(), expected);
                let prompt = assert_dispatch(&h, 1, b, cut_b);
                h.handle_provider_response_finished(provider_text_response(
                    &prompt,
                    old.agent_id.clone(),
                    "done",
                ))
                .expect("finish B");
            }
            assert_only_wake(&h, &cid, a);
            navigate(&mut h, &cid, a);
            let fresh = request(&h);
            grant(&mut h, &fresh);
            assert_dispatch(&h, 1 + expected.len(), a, cut_a);
            expected.push(fresh.admission_id);
            assert_eq!(executions(), expected);
            assert!(
                h.agent_runtime.agent_registry.agents[&cid]
                    .dispatch
                    .pending_message_wakes
                    .is_empty()
            );
            h.shutdown().expect("shutdown");
        }
    }
}

#[derive(Clone, Copy)]
enum Destination {
    IdleSibling,
    OwedSibling,
    SameHead,
}

#[test]
fn deferred_navigation_after_capacity_rejection_only_retries_current_owner() {
    use Destination::*;
    for destination in [IdleSibling, OwedSibling, SameHead] {
        let temp = TempDir::new().expect("temp");
        let mut h = quiet_provider_harness(temp.path()).expect("harness");
        let cid = ensure_test_user_agent(&mut h);
        let id = durable_agent_id_for_conversation(&h, &cid);
        let (b, cut_b) = sibling(&mut h, &cid, matches!(destination, OwedSibling));
        connect_test_tool(&mut h, "checkpoint");
        h.handle_extension_event(
            "checkpoint",
            TestProtocolItem::Message(TestMessage::Intercept(Intercept {
                selectors: vec![EventSelector::Exact(
                    tau_proto::EventName::AGENT_INFERENCE_DISPATCH_STARTED,
                )],
                priority: InterceptionPriority::new(0),
            })),
        )
        .expect("intercept checkpoint");
        let pass = |h: &mut Harness| {
            h.handle_extension_event(
                "checkpoint",
                TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
                    action: InterceptAction::Pass(None),
                })),
            )
            .expect("pass checkpoint");
        };
        let a = wake(&mut h, &cid, "branch-a");
        assert!(h.runtime_io.publication.pending_intercept.is_some());
        let parked_head = head(&h, &cid);
        let target = if matches!(destination, SameHead) {
            parked_head
        } else {
            b
        };
        navigate(&mut h, &cid, target);
        assert_eq!(head(&h, &cid), parked_head);
        reject_next_semantic_admission(&h);
        pass(&mut h);
        assert_eq!(checkpoints(&h).len(), 1);
        match destination {
            IdleSibling => {
                assert_eq!(head(&h, &cid), b);
                h.retry_capacity_rejected_activations();
                h.try_advance_queue();
                assert!(h.runtime_io.publication.pending_intercept.is_none());
                assert_eq!(checkpoints(&h).len(), 1);
                assert_eq!(
                    event_log_count(&h, |e| matches!(e, Event::AgentPromptCreated(_))),
                    1
                );
                assert!(
                    !h.agent_runtime.agent_registry.agents[&cid]
                        .dispatch
                        .pending_replay_activation
                );
                assert_only_wake(&h, &cid, a);
            }
            SameHead => {
                assert_eq!(
                    h.runtime_io.publication.capacity_rejected_activations[&cid].through,
                    parked_head
                );
                assert!(h.runtime_io.publication.pending_intercept.is_none());
                h.retry_capacity_rejected_activations();
                assert!(h.runtime_io.publication.pending_intercept.is_some());
                pass(&mut h);
                assert_dispatch(&h, 1, a, Root);
            }
            OwedSibling => {
                assert!(h.runtime_io.publication.pending_intercept.is_some());
                pass(&mut h);
                let prompt = assert_dispatch(&h, 1, b, cut_b);
                assert_only_wake(&h, &cid, a);
                h.handle_provider_response_finished(provider_text_response(
                    &prompt,
                    id.clone(),
                    "done",
                ))
                .expect("finish B");
                h.shutdown().expect("shutdown");
                drop(h);
                wait_for_session_unlock(temp.path(), "s1");
                h = quiet_provider_harness_with_start_reason(
                    temp.path(),
                    tau_proto::SessionStartReason::Resume,
                )
                .expect("resume");
                let cid = h
                    .runtime_agent_id_for_target_agent(Some(id.as_str()))
                    .expect("restored agent");
                assert_only_wake(&h, &cid, a);
                navigate(&mut h, &cid, a);
                // The restored turn also folds a passive resume notice after A.
                let starts = checkpoints(&h);
                assert_eq!(starts.len(), 1);
                assert_eq!(starts[0].activation_cut, Root);
                assert!(
                    h.session_runtime
                        .agent_store
                        .agent(id.as_str())
                        .expect("tree")
                        .contains_head_ancestry(a, starts[0].through)
                );
                assert!(
                    h.agent_runtime.agent_registry.agents[&cid]
                        .dispatch
                        .pending_message_wakes
                        .is_empty()
                );
            }
        }
        h.shutdown().expect("shutdown");
    }
}

/// The capacity edge already restarted preparation. Ordinary navigation drains
/// skip the retained owner, so losing this admission would strand the wake.
#[test]
fn navigation_to_retained_owner_preserves_only_matching_retry_preparation() {
    for fold_notices in [false, true] {
        let temp = TempDir::new().expect("temp");
        let mut h = quiet_provider_harness(temp.path()).expect("harness");
        let cid = ensure_test_user_agent(&mut h);
        let (source, _frames) = admission_provider(&mut h);
        let a = if fold_notices {
            h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("A".into()))
                .expect("dispatch");
            before_discovery_head(
                &h,
                &durable_agent_id_for_conversation(&h, &cid),
                head(&h, &cid),
            )
        } else {
            wake(&mut h, &cid, "branch-a")
        };
        let initial = h.prompt_coordination.provider_admission.pending[&cid]
            .request
            .clone();
        h.handle_extension_event_inner(
            &source,
            Event::ProviderProfileEpochReported(tau_proto::ProviderProfileEpochReport {
                provider: initial.model.provider.clone(),
                profile_epoch: 1,
            }),
        )
        .expect("profile");
        report_admission(&mut h, &source, &initial, 1, Prepared);
        reject_next_semantic_admission(&h);
        report_admission(&mut h, &source, &initial, 1, Ready);
        assert!(
            h.runtime_io
                .publication
                .capacity_rejected_activations
                .contains_key(&cid)
        );
        let current = head(&h, &cid);
        let cut = h.runtime_io.publication.capacity_rejected_activations[&cid].activation_cut;
        if fold_notices {
            h.prompt_coordination
                .pending_notices
                .restore_background_notices
                .insert(
                    (
                        h.session_runtime.current_session_id.clone(),
                        durable_agent_id_for_conversation(&h, &cid),
                    ),
                    vec!["lost first".to_owned(), "lost second".to_owned()],
                );
        }
        h.handle_publication_capacity_ready();
        let retry = h.prompt_coordination.provider_admission.pending[&cid]
            .request
            .clone();
        assert_ne!(initial.admission_id, retry.admission_id);
        assert_eq!(head(&h, &cid) != current, fold_notices);
        navigate(&mut h, &cid, current);
        assert_eq!(
            event_log_count(
                &h,
                |e| matches!(e, Event::AgentHeadMoved(m) if m.head == current)
            ),
            1
        );
        for stage in [Prepared, Ready] {
            report_admission(&mut h, &source, &retry, 1, stage);
        }
        let expected = if fold_notices {
            let fresh = h.prompt_coordination.provider_admission.pending[&cid]
                .request
                .clone();
            assert_ne!(fresh.admission_id, retry.admission_id);
            for stage in [Prepared, Ready] {
                report_admission(&mut h, &source, &fresh, 1, stage);
            }
            fresh.agent_prompt_id
        } else {
            retry.agent_prompt_id
        };
        assert_eq!(assert_dispatch(&h, 0, a, cut), expected);
        assert_eq!(
            event_log_count(&h, |e| matches!(e, Event::AgentPromptCreated(_))),
            1
        );
        assert!(
            !h.runtime_io
                .publication
                .capacity_rejected_activations
                .contains_key(&cid)
        );
        h.shutdown().expect("shutdown");
    }
}

/// Interception with queued unrelated traffic leaves no committed watermark
/// to protect the steer while the provider is still preparing the successor.
#[test]
fn output_length_admission_reserves_cut_ahead_of_queued_and_fresh_input() {
    let temp = TempDir::new().expect("temp");
    let mut h = quiet_provider_harness(temp.path()).expect("harness");
    let cid = ensure_test_user_agent(&mut h);
    h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("begin".into()))
        .expect("dispatch");
    let initial = read_nth_prompt_created(&h, 0);
    let (source, frames) = admission_provider(&mut h);
    let executed = |req: &tau_proto::ProviderAttemptPreparation| {
        frames
            .lock()
            .expect("frames")
            .iter()
            .find_map(|frame| match peel_inner_event(&frame.frame) {
                Some(Event::AgentProviderAttemptExecuteRequested(e))
                    if e.admission_id == req.admission_id =>
                {
                    Some(e.prompt.clone())
                }
                _ => None,
            })
            .expect("delivered request")
    };
    connect_test_tool(&mut h, "hold-steer");
    h.handle_extension_event(
        "hold-steer",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(
                tau_proto::EventName::AGENT_PROMPT_STEERED,
            )],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("intercept");
    h.handle_provider_response_finished(reasoning_only_length_response(&initial, 7))
        .expect("plan");
    h.publish_event(None, draft_event("other traffic"));
    h.handle_intercept_reply(
        &crate::test_connection_id("hold-steer"),
        InterceptReply {
            action: InterceptAction::Pass(None),
        },
    )
    .expect("commit steer");
    let cut = head(&h, &cid);
    let request = h.prompt_coordination.provider_admission.pending[&cid]
        .request
        .clone();
    h.handle_extension_event_inner(
        &source,
        Event::ProviderProfileEpochReported(tau_proto::ProviderProfileEpochReport {
            provider: request.model.provider.clone(),
            profile_epoch: 1,
        }),
    )
    .expect("profile");
    let agent = &h.agent_runtime.agent_registry.agents[&cid];
    assert!(matches!(
        agent.turn.output_length_continuation,
        crate::agent::OutputLengthContinuationState::OwnerReady(_)
    ));
    assert!(!agent.dispatch.pending_replay_activation);
    assert!(matches!(
        agent.dispatch.activation_dispatch,
        crate::agent::ActivationDispatchState::None
    ));
    assert!(!h.has_deferred_prompt_dispatch_for(&cid));
    h.agent_runtime
        .agent_registry
        .agents
        .get_mut(&cid)
        .expect("agent")
        .dispatch
        .pending_prompts
        .push_back(PendingPrompt::user("queued-first".into()));
    h.submit_user_prompt(test_session_id("s1"), "submitted-next".into())
        .expect("submit");
    h.try_advance_queue();
    assert_eq!(head(&h, &cid), cut);
    assert_eq!(
        h.prompt_coordination.provider_admission.pending[&cid]
            .request
            .admission_id,
        request.admission_id
    );
    for stage in [Prepared, Ready] {
        report_admission(&mut h, &source, &request, 1, stage);
    }
    assert_eq!(checkpoints(&h).len(), 2);
    let successor = executed(&request);
    let context = format!("{:?}", successor.context);
    assert!(context.contains(tau_proto::OUTPUT_LENGTH_CONTINUATION_INSTRUCTION));
    assert!(!context.contains("queued-first") && !context.contains("submitted-next"));
    h.handle_disconnect(&crate::test_connection_id("hold-steer"));
    h.handle_provider_response_finished(provider_text_response(
        &successor.agent_prompt_id,
        successor.agent_id,
        "done",
    ))
    .expect("finish");
    let next = h.prompt_coordination.provider_admission.pending[&cid]
        .request
        .clone();
    for stage in [Prepared, Ready] {
        report_admission(&mut h, &source, &next, 1, stage);
    }
    assert_eq!(checkpoints(&h).len(), 3);
    let ordinary = executed(&next);
    let context = format!("{:?}", ordinary.context);
    assert!(
        context.find("queued-first").expect("queued")
            < context.find("submitted-next").expect("fresh")
    );
    h.shutdown().expect("shutdown");
}

/// Neither a restored steer nor a rejected live checkpoint grants a passive
/// sibling a replay activation when the original turn is retired.
#[test]
fn output_length_retired_owner_does_not_activate_passive_sibling() {
    for cold in [true, false] {
        let temp = TempDir::new().expect("temp");
        let mut h = quiet_provider_harness(temp.path()).expect("harness");
        let cid = ensure_test_user_agent(&mut h);
        h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("initial".into()))
            .expect("dispatch");
        let initial = read_nth_prompt_created(&h, 0);
        if !cold {
            connect_test_tool(&mut h, "hold-owner");
            h.handle_extension_event(
                "hold-owner",
                TestProtocolItem::Message(TestMessage::Intercept(Intercept {
                    selectors: vec![EventSelector::Exact(
                        tau_proto::EventName::AGENT_INFERENCE_DISPATCH_STARTED,
                    )],
                    priority: InterceptionPriority::new(0),
                })),
            )
            .expect("intercept");
        }
        h.handle_provider_response_finished(reasoning_only_length_response(&initial, 7))
            .expect("plan");
        if cold {
            let records = h
                .session_runtime
                .agent_store
                .snapshot_agent_events_for_test(initial.agent_id.as_str())
                .expect("records");
            let end = records
                .iter()
                .position(|record| matches!(&record.event, Event::AgentPromptSteered(_)))
                .expect("steer")
                + 1;
            h.shutdown().expect("shutdown");
            drop(h);
            rewrite_agent_records(temp.path(), &initial.agent_id, &records[..end]);
            h = quiet_provider_harness_for_with_start_reason_storage_mode_and_hook(
                "s1",
                temp.path(),
                tau_proto::SessionStartReason::Resume,
                crate::HarnessStorageMode::Durable,
                Some(Box::new(|h| {
                    admission_provider(h);
                })),
            )
            .expect("cold restore");
        } else {
            reject_next_semantic_admission(&h);
            h.handle_intercept_reply(
                &crate::test_connection_id("hold-owner"),
                InterceptReply {
                    action: InterceptAction::Pass(None),
                },
            )
            .expect("reject owner");
        }
        let cid = h.agent_runtime.agent_registry.agent_routes[initial.agent_id.as_str()].clone();
        if cold {
            assert!(
                h.prompt_coordination
                    .provider_admission
                    .pending
                    .contains_key(&cid)
            );
        } else {
            assert!(
                h.agent_runtime.agent_registry.agents[&cid]
                    .dispatch
                    .pending_replay_activation
            );
        }
        let sibling = h
            .append_direct_agent_semantic_event(
                initial.agent_id.as_str(),
                tau_core::AgentEventParent::Root,
                Event::AgentUserMessageInjected(tau_proto::AgentUserMessageInjected {
                    discovery_context: None,
                    agent_id: initial.agent_id.clone(),
                    text: "sibling".into(),
                    inference_activation: false,
                    message_class: Default::default(),
                }),
            )
            .expect("sibling")
            .selected_head_id
            .expect("node");
        h.publish_for_agent(
            &cid,
            Event::AgentHeadMoved(tau_proto::AgentHeadMoved {
                agent_id: initial.agent_id.clone(),
                head: Node(sibling),
            }),
        );
        if !cold {
            h.handle_disconnect(&crate::test_connection_id("hold-owner"));
        }
        h.drain_publish_idle_dispatches();
        h.try_advance_queue();
        assert!(
            !h.prompt_coordination
                .provider_admission
                .pending
                .contains_key(&cid)
        );
        let events = event_log_events(&h);
        assert_eq!(
            events
                .iter()
                .filter(|e| matches!(e, Event::AgentOuterTurnFinished(_)))
                .count(),
            1
        );
        assert_eq!(checkpoints(&h).len(), if cold { 1 } else { 2 });
        h.submit_user_prompt(test_session_id("s1"), "real sibling work".into())
            .expect("submit");
        if cold {
            let req = h.prompt_coordination.provider_admission.pending[&cid]
                .request
                .clone();
            let source = crate::test_connection_id("retry-provider");
            h.handle_extension_event_inner(
                &source,
                Event::ProviderProfileEpochReported(tau_proto::ProviderProfileEpochReport {
                    provider: req.model.provider.clone(),
                    profile_epoch: 1,
                }),
            )
            .expect("profile");
            for stage in [Prepared, Ready] {
                report_admission(&mut h, &source, &req, 1, stage);
            }
        }
        assert_eq!(checkpoints(&h).len(), if cold { 2 } else { 3 });
        assert_eq!(
            event_log_count(&h, |e| matches!(e, Event::AgentPromptStarted(_))),
            if cold { 1 } else { 2 }
        );
        h.shutdown().expect("shutdown");
    }
}
