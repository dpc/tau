use super::*;
use crate::harness::subagents_tool::WatchRetirementDeliveryOutcome;
use crate::harness::tests::dispatch::provider_tool_response;

const OWNER: &str = "park-watch-retirement";
const PROMPT_TERMINAL_OWNER: &str = "park-watcher-prompt-terminal";

fn create_agent(h: &mut Harness) -> (tau_proto::AgentId, AgentId) {
    let cid = h.create_durable_user_agent(
        h.session_runtime.current_session_id.clone(),
        &h.config.selected_role.clone(),
    );
    let id = durable_agent_id_for_conversation(h, &cid);
    finish_test_agent_context_wait(h, &id);
    (id, cid)
}

fn watch(h: &mut Harness, watcher: &tau_proto::AgentId, watched: &tau_proto::AgentId) {
    h.set_agent_watch(
        watcher.as_str(),
        watched.as_str(),
        true,
        tau_proto::AgentWatchUpdateCause::AgentWatchEnable,
    );
}

fn intercept_lifecycle(h: &mut Harness) {
    intercept(h, OWNER, tau_proto::EventName::AGENT_MESSAGE_RECEIVED);
}

fn intercept(h: &mut Harness, owner: &str, name: tau_proto::EventName) {
    connect_test_tool(h, owner);
    h.handle_extension_event(
        owner,
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(name)],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("intercept lifecycle");
}

fn pass_lifecycle(h: &mut Harness) {
    pass(h, OWNER);
}

fn pass(h: &mut Harness, owner: &str) {
    h.handle_extension_event(
        owner,
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(None),
        })),
    )
    .expect("pass lifecycle");
}

fn lifecycle_count(store: &tau_core::AgentStore, watcher: &tau_proto::AgentId) -> usize {
    store
        .snapshot_agent_events_for_test(watcher.as_str())
        .expect("watcher journal")
        .iter()
        .filter(|record| {
            matches!(
                &record.event,
                Event::AgentMessageReceived(message)
                    if message.kind == tau_proto::AgentMessageKind::WatchLifecycle
            )
        })
        .count()
}

#[test]
fn busy_first_watcher_unload_releases_parked_lifecycle() {
    unload_busy_watcher(true);
}

#[test]
fn survivor_first_watcher_unload_fails_deferred_lifecycle() {
    unload_busy_watcher(false);
}

fn unload_busy_watcher(busy_first: bool) {
    let tmp = TempDir::new().expect("tempdir");
    let mut h = echo_harness(tmp.path()).expect("harness");
    ensure_test_user_agent(&mut h);
    let (watched, watched_cid) = create_agent(&mut h);
    let mut watchers = [create_agent(&mut h), create_agent(&mut h)];
    watchers.sort_by(|a, b| a.0.cmp(&b.0));
    let (busy, busy_cid) = &watchers[usize::from(!busy_first)];
    let (survivor, _) = &watchers[usize::from(busy_first)];
    watch(&mut h, busy, &watched);
    watch(&mut h, survivor, &watched);

    h.dispatch_prompt_for_agent(busy_cid, PendingPrompt::user("keep busy".to_owned()))
        .expect("dispatch inference");
    let prompt_id = agent_tree_for_conversation(&h, busy_cid)
        .unresolved_marked_inference_checkpoint()
        .expect("real unresolved inference")
        .agent_prompt_id
        .clone();
    intercept_lifecycle(&mut h);

    if busy_first {
        // New teardown work must not take the survivor's place in the FIFO.
        intercept(
            &mut h,
            PROMPT_TERMINAL_OWNER,
            tau_proto::EventName::AGENT_PROMPT_TERMINATED,
        );
    }

    h.remove_agent(&watched_cid);
    let parked = h
        .runtime_io
        .publication
        .pending_intercept
        .as_ref()
        .expect("parked lifecycle");
    assert!(matches!(
        &parked.event,
        Event::AgentMessageReceived(message)
            if message.sender_id == watched && message.recipient_id == watchers[0].0
    ));

    h.remove_agent(busy_cid);
    if !busy_first {
        let retirement = &h.agent_runtime.agent_watch.pending_retirements[watched.as_str()];
        assert_eq!(
            retirement.outcome_for_test(busy),
            Some(WatchRetirementDeliveryOutcome::Failed)
        );
        assert_eq!(
            retirement.outcome_for_test(survivor),
            Some(WatchRetirementDeliveryOutcome::Pending)
        );
        assert_eq!(lifecycle_count(&h.session_runtime.agent_store, survivor), 0);
        pass_lifecycle(&mut h);
    }

    assert_eq!(lifecycle_count(&h.session_runtime.agent_store, survivor), 1);
    assert_eq!(lifecycle_count(&h.session_runtime.agent_store, busy), 0);
    assert!(h.agent_runtime.agent_watch.pending_retirements.is_empty());
    assert!(h.watchers_for_agent(watched.as_str()).is_empty());
    if busy_first {
        // A reply from the suspended watcher interceptor cannot release the
        // other responder's terminal or resurrect the canceled append.
        pass_lifecycle(&mut h);
        assert!(matches!(
            h.runtime_io.publication.pending_intercept.as_ref().map(|parked| &parked.event),
            Some(Event::AgentPromptTerminated(terminal)) if terminal.agent_prompt_id == prompt_id
        ));
        pass(&mut h, PROMPT_TERMINAL_OWNER);
    }
    let events = event_log_events(&h);
    assert!(events.iter().any(|event| matches!(
        event,
        Event::AgentWatchesUpdated(snapshot)
            if snapshot.watcher_id == *survivor
                && snapshot.changed_agent_id.as_ref() == Some(&watched)
                && snapshot.cause == tau_proto::AgentWatchUpdateCause::WatcherPruned
                && snapshot.watched_agent_ids.is_empty()
    )));
    assert!(events.iter().any(|event| matches!(
        event,
        Event::SessionAgentUnloaded(unloaded) if unloaded.agent_id == *busy
    )));

    h.shutdown().expect("shutdown");
    drop(h);
    let store = tau_core::AgentStore::open(tmp.path().join("agents")).expect("cold replay");
    assert_eq!(lifecycle_count(&store, survivor), 1);
    assert_eq!(lifecycle_count(&store, busy), 0);
    assert_eq!(
        store
            .snapshot_agent_events_for_test(busy.as_str())
            .expect("busy journal")
            .iter()
            .filter(|record| matches!(
                &record.event,
                Event::AgentPromptTerminated(terminal) if terminal.agent_prompt_id == prompt_id
            ))
            .count(),
        1
    );
}

/// A normal Pass is not permission to append to a recipient that entered
/// teardown after interception began, even if early cancellation was bypassed.
#[test]
fn lifecycle_commit_rejects_stale_watcher() {
    let tmp = TempDir::new().expect("tempdir");
    let mut h = echo_harness(tmp.path()).expect("harness");
    ensure_test_user_agent(&mut h);
    let (watched, watched_cid) = create_agent(&mut h);
    let (second, second_cid) = create_agent(&mut h);
    let (watcher, watcher_cid) = create_agent(&mut h);
    watch(&mut h, &watcher, &watched);
    watch(&mut h, &watcher, &second);
    intercept_lifecycle(&mut h);

    h.remove_agent(&watched_cid);
    assert!(h.runtime_io.publication.pending_intercept.is_some());
    h.prompt_coordination
        .standalone_accounting
        .pending_agent_removals
        .insert(watcher_cid.clone());
    pass_lifecycle(&mut h);
    assert_eq!(lifecycle_count(&h.session_runtime.agent_store, &watcher), 0);
    assert!(h.agent_runtime.agent_watch.pending_retirements.is_empty());
    assert!(h.watchers_for_agent(watched.as_str()).is_empty());

    // A fresh retirement must skip the same ineligible watcher altogether.
    h.remove_agent(&second_cid);
    assert!(h.runtime_io.publication.pending_intercept.is_none());
    assert!(h.watchers_for_agent(second.as_str()).is_empty());
    assert!(event_log_events(&h).iter().all(|event| !matches!(
        event,
        Event::AgentWatchesUpdated(snapshot)
            if snapshot.watcher_id == watcher
                && snapshot.cause == tau_proto::AgentWatchUpdateCause::WatcherPruned
    )));
    h.prompt_coordination
        .standalone_accounting
        .pending_agent_removals
        .remove(&watcher_cid);
    h.shutdown().expect("shutdown");
}

/// Shutdown closes extension admission but still commits parked lifecycle
/// facts for recipients that remain loaded in that session.
#[test]
fn shutdown_preserves_parked_lifecycle_for_surviving_watcher() {
    let tmp = TempDir::new().expect("tempdir");
    let mut h = echo_harness(tmp.path()).expect("harness");
    ensure_test_user_agent(&mut h);
    let (watched, watched_cid) = create_agent(&mut h);
    let (watcher, _) = create_agent(&mut h);
    watch(&mut h, &watcher, &watched);
    intercept_lifecycle(&mut h);
    h.remove_agent(&watched_cid);
    assert!(h.runtime_io.publication.pending_intercept.is_some());

    h.shutdown().expect("shutdown");
    drop(h);
    let store = tau_core::AgentStore::open(tmp.path().join("agents")).expect("cold replay");
    assert_eq!(lifecycle_count(&store, &watcher), 1);
}

/// A delegate still waiting for its foreground tool cancellation must no
/// longer own a parked lifecycle receive.
#[test]
fn delegate_cancel_releases_lifecycle_before_foreground_terminal() {
    let tmp = TempDir::new().expect("tempdir");
    let mut h = echo_harness(tmp.path()).expect("harness");
    ensure_test_user_agent(&mut h);
    let (watched, watched_cid) = create_agent(&mut h);
    let (delegate, delegate_cid) = create_agent(&mut h);
    let parent_call = ToolCallId::from("call-delegate-parent");
    h.agent_runtime
        .agent_registry
        .agents
        .get_mut(&delegate_cid)
        .expect("delegate")
        .identity
        .parent_tool_call_id = Some(parent_call.clone());
    watch(&mut h, &delegate, &watched);

    h.dispatch_prompt_for_agent(&delegate_cid, PendingPrompt::user("run a tool".to_owned()))
        .expect("dispatch inference");
    let call = "call-delegate-foreground";
    let response = provider_tool_response(
        &read_nth_prompt_created(&h, 0),
        call,
        "read",
        CborValue::Map(vec![(
            CborValue::Text("path".to_owned()),
            CborValue::Text("/nonexistent/delegate-watch-retirement".to_owned()),
        )]),
    );
    h.handle_provider_response_finished(response)
        .expect("start foreground tool");
    let call_id = ToolCallId::from(call);
    assert!(h.tool_terminal_has_open_durable_owner(&delegate_cid, &call_id));
    assert!(h.is_running_tool_call(&call_id));

    const TERMINAL_OWNER: &str = "park-delegate-terminal";
    intercept(&mut h, TERMINAL_OWNER, tau_proto::EventName::TOOL_CANCELLED);
    intercept_lifecycle(&mut h);
    h.remove_agent(&watched_cid);
    assert!(matches!(
        h.runtime_io.publication.pending_intercept.as_ref().map(|parked| &parked.event),
        Some(Event::AgentMessageReceived(message)) if message.recipient_id == delegate
    ));

    let earlier_publication = draft_event("already queued before delegate cancellation");
    h.publish_event(None, earlier_publication.clone());
    h.cancel_delegate_side_conversation(&parent_call);
    assert!(
        h.agent_runtime.agent_registry.agents[&delegate_cid]
            .dispatch
            .terminating
    );
    assert!(matches!(
        h.runtime_io.publication.pending_intercept.as_ref().map(|parked| &parked.event),
        Some(Event::ToolCancelled(terminal)) if terminal.call_id == call_id
    ));
    assert!(event_log_events(&h).contains(&earlier_publication));
    assert!(h.agent_runtime.agent_watch.pending_retirements.is_empty());
    assert_eq!(
        lifecycle_count(&h.session_runtime.agent_store, &delegate),
        0
    );
    pass_lifecycle(&mut h);
    pass(&mut h, TERMINAL_OWNER);
    assert!(!h.is_running_tool_call(&call_id));
    assert_eq!(
        lifecycle_count(&h.session_runtime.agent_store, &delegate),
        0
    );
    h.shutdown().expect("shutdown");
}

// A graph is legal iff some assignment of distinct ranks orders every
// edge strictly forward. No reachability walk or incremental cycle checks.
type Graph = [[bool; 3]; 3];

fn ordered(graph: Graph) -> bool {
    [
        [0, 1, 2],
        [0, 2, 1],
        [1, 0, 2],
        [1, 2, 0],
        [2, 0, 1],
        [2, 1, 0],
    ]
    .iter()
    .any(|rank| (0..3).all(|i| (0..3).all(|j| !graph[i][j] || rank[i] < rank[j])))
}

#[test]
fn bounded_watch_dags_and_retirement() {
    use tau_proto::AgentWatchUpdateCause::{AgentStart, AgentWatchDisable, AgentWatchEnable};
    let mut dags = 0;
    for mask in 0..512 {
        let graph: Graph =
            std::array::from_fn(|i| std::array::from_fn(|j| mask & (1 << (3 * i + j)) != 0));
        if !ordered(graph) {
            continue;
        }
        dags += 1;
        let tmp = TempDir::new().expect("tempdir");
        let mut h = echo_harness_memory_only(tmp.path()).expect("harness");
        ensure_test_user_agent(&mut h);
        let agents = [
            create_agent(&mut h),
            create_agent(&mut h),
            create_agent(&mut h),
        ];
        let ids = agents.each_ref().map(|(id, _)| id.as_str());
        let check = |h: &Harness, expected: Graph| {
            let watches = &h.agent_runtime.agent_watch;
            for (i, a) in ids.iter().copied().enumerate() {
                for (j, b) in ids.iter().copied().enumerate() {
                    let present = expected[i][j];
                    assert_eq!(
                        watches.forward.get(a).is_some_and(|s| s.contains(b)),
                        present,
                        "{expected:?} {i}->{j}"
                    );
                    assert_eq!(
                        watches.reverse.get(b).is_some_and(|s| s.contains(a)),
                        present
                    );
                    assert_eq!(
                        watches
                            .subscriptions
                            .contains_key(&(a.to_owned(), b.to_owned())),
                        present
                    );
                }
            }
        };
        for (i, row) in graph.iter().enumerate() {
            for (j, &edge) in row.iter().enumerate() {
                if edge {
                    h.try_set_agent_watch(ids[i], ids[j], true, AgentWatchEnable)
                        .expect("build DAG");
                }
            }
        }
        check(&h, graph);
        for (i, &a) in ids.iter().enumerate() {
            for (j, &b) in ids.iter().enumerate() {
                // Include the parent-enable operation issued by the builtin at
                // StartAgentAccepted; not a test of the tool's own routing.
                for (enable, cause) in [
                    (true, AgentStart),
                    (true, AgentWatchEnable),
                    (false, AgentWatchDisable),
                ] {
                    let mut next = graph;
                    next[i][j] = enable;
                    let legal = i != j && ordered(next);
                    let result = h.try_set_agent_watch(a, b, enable, cause);
                    assert_eq!(
                        result.is_ok(),
                        legal,
                        "{mask:b} {i}->{j} {cause:?}: {result:?}"
                    );
                    check(&h, if legal { next } else { graph });
                    if legal && graph != next {
                        h.try_set_agent_watch(
                            a,
                            b,
                            !enable,
                            if enable {
                                AgentWatchDisable
                            } else {
                                AgentWatchEnable
                            },
                        )
                        .expect("restore edge");
                        check(&h, graph);
                    }
                }
            }
        }
        // By relabelling, vertex 1 covers every retirement position.
        h.remove_agent(&agents[1].1);
        let mut surviving = graph;
        for (i, row) in surviving.iter_mut().enumerate() {
            row[1] = false;
            if i != 1 {
                assert_eq!(
                    lifecycle_count(&h.session_runtime.agent_store, &agents[i].0),
                    usize::from(graph[i][1]),
                    "{mask:b} watcher={i}"
                );
            }
        }
        surviving[1] = [false; 3];
        check(&h, surviving);
        assert!(
            h.try_set_agent_watch(ids[0], ids[1], true, AgentWatchEnable)
                .is_err()
        );
        check(&h, surviving);
        h.shutdown().expect("shutdown");
    }
    assert_eq!(dags, 25);
}
