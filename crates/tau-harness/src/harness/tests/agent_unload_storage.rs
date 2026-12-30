use std::fs::{self, File, OpenOptions};

use fs2::FileExt as _;
use tau_proto::{
    AgentMetadataKey, AgentMetadataSet, AgentMetadataUnset, MessageAgentTarget, MessageDeleted,
    MessageDelivered, MessageEdited, MessageFactId, MessageFactRef, MessageParty,
    MessagePublisherId, RawMessagePublisherId, UnloadSessionAgent, UnloadSessionAgentOutcome,
};

use super::agent_unload::{directed_outcome, request};
use super::history_reader::reload_runtime_with_incarnation;
use super::*;

const WAIT_FOR_STORAGE: Duration = Duration::from_secs(5);

fn create_saved_agent(h: &mut Harness) -> AgentId {
    let cid = h
        .try_create_durable_user_agent(
            h.session_runtime.current_session_id.clone(),
            &h.config.selected_role.clone(),
        )
        .expect("create durable agent through managed storage");
    durable_agent_id_for_conversation(h, &cid)
}

/// A stop before creation has no local role, even if a different writer later
/// creates that journal. An unloaded agent keeps its role without the journal.
#[test]
fn stopped_agent_list_uses_only_local_start_roles() {
    use crate::internal_tools::{InternalAgentState, InternalToolHost};

    let temp = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(temp.path()).expect("managed harness");
    let retired = create_saved_agent(&mut h);
    let original = h.config.selected_role.clone();
    let operator = connect_operator(&mut h);
    let unload = request(retired.clone());
    request_unload(&mut h, &unload);
    assert_eq!(
        directed_outcome(&operator, &unload),
        Some(UnloadSessionAgentOutcome::Unloaded)
    );
    await_cold_storage(&mut h, &retired);
    let journal = agent_dir(&h, &retired).join("events.cbor");
    fs::rename(&journal, journal.with_extension("hidden")).expect("hide retired journal");

    let stopped = crate::parse_agent_id("stopped-before-creation");
    h.agent_runtime
        .agent_registry
        .stopped_ids
        .insert(stopped.clone());
    project_agent_fixture(temp.path())
        .append_agent_event(
            stopped.as_str(),
            None,
            Event::AgentStarted(tau_proto::AgentStarted {
                creator: Some(tau_proto::AgentCreator::default()),
                agent_id: stopped.clone(),
                parent_agent: None,
                role: "foreign".into(),
                display_name: None,
                metadata: Vec::new(),
                ephemeral: false,
            }),
        )
        .expect("seed cold role");
    assert_eq!(
        h.session_runtime
            .agent_store
            .agent_started_role(stopped.as_str())
            .expect("cold read")
            .as_deref(),
        Some("foreign")
    );

    h.config.selected_role = "fallback".into();
    let summaries = InternalToolHost::new(&mut h).current_agent_summaries();
    for (id, role) in [
        (retired, original),
        (stopped, h.config.selected_role.clone()),
    ] {
        let row = summaries
            .iter()
            .find(|row| row.agent_id == id.as_str())
            .expect("stopped agent");
        assert_eq!(row.state, InternalAgentState::Stopped);
        assert_eq!(row.role, role);
    }
}

/// A connected publisher may omit a previously published key on reload.
#[test]
fn operator_unload_scopes_extension_values_to_one_live_initialization() {
    let temp = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(temp.path()).expect("managed harness");
    let agent = create_saved_agent(&mut h);
    let other = create_saved_agent(&mut h);
    connect_ready_configured_extension(
        &mut h,
        "publisher",
        "publisher",
        tau_proto::ClientKind::Tool,
    );
    let publish = |h: &mut Harness, id: &AgentId, key: &str| {
        let event = tau_proto::ExtAgentContextPublish {
            session_id: h.session_runtime.current_session_id.clone(),
            agent_id: id.clone(),
            agent_initialization_id: h.prompt_coordination.context_discovery.frozen_agents[id]
                .initialization_id
                .clone(),
            key: key.into(),
            value: tau_proto::AgentContextValue(serde_json::json!("visible")),
        };
        h.apply_agent_context_publish(&crate::test_connection_id("publisher"), event.clone());
        event
    };
    let values = |h: &Harness, id: &AgentId| {
        h.prompt_coordination
            .context_discovery
            .agent_context
            .template_value(Some(id))
    };
    let first = publish(&mut h, &agent, "old");
    publish(&mut h, &other, "other");
    let operator = connect_operator(&mut h);
    let unload = request(agent.clone());
    reject_next_semantic_admission(&h);
    request_unload(&mut h, &unload);
    assert_eq!(
        directed_outcome(&operator, &unload),
        Some(UnloadSessionAgentOutcome::TransitionRejected)
    );
    assert_eq!(values(&h, &agent)["old"][0]["value"], "visible");

    request_unload(&mut h, &unload);
    assert_eq!(
        directed_outcome(&operator, &unload),
        Some(UnloadSessionAgentOutcome::Unloaded)
    );
    assert_eq!(values(&h, &agent), serde_json::json!({}));
    await_cold_storage(&mut h, &agent);
    reload_runtime_with_incarnation(&mut h, &agent, 999);
    drive_storage_until(&mut h, |h| !h.has_retired_agent(&agent));
    let second = publish(&mut h, &agent, "new");
    assert_ne!(
        first.agent_initialization_id,
        second.agent_initialization_id
    );
    h.apply_agent_context_publish(&crate::test_connection_id("publisher"), first);
    let current = values(&h, &agent);
    assert!(current.get("old").is_none());
    assert_eq!(current["new"][0]["value"], "visible");
    assert_eq!(current["delegate_roles"][0]["extension_name"], "harness");
    assert_eq!(values(&h, &other)["other"][0]["value"], "visible");
    h.shutdown().expect("shutdown");
    drop(h);
    let resumed = quiet_provider_harness_with_start_reason(
        temp.path(),
        tau_proto::SessionStartReason::Resume,
    )
    .expect("resume");
    assert!(values(&resumed, &agent).get("new").is_none());
    assert!(values(&resumed, &agent).get("old").is_none());
}

fn agent_dir(h: &Harness, agent: &AgentId) -> PathBuf {
    h.session_runtime
        .agent_store
        .agents_dir()
        .join(agent.as_str())
}

#[cfg(target_os = "linux")]
fn descriptor_counts(agent_dir: &Path) -> (usize, usize) {
    // /proc/self/fd shows resolved paths even if the fixture uses a symlink.
    let agent_dir = agent_dir.canonicalize().expect("resolve agent directory");
    let journal = agent_dir.join("events.cbor");
    let lock = agent_dir.join("lock");
    let mut counts = (0, 0);
    for entry in fs::read_dir("/proc/self/fd").expect("process descriptors") {
        // Unrelated worker descriptors may close between readdir and readlink.
        let Ok(target) = fs::read_link(entry.expect("descriptor entry").path()) else {
            continue;
        };
        if target == journal {
            counts.0 += 1;
        }
        if target == lock {
            counts.1 += 1;
        }
    }
    counts
}

fn lock_file(agent_dir: &Path) -> File {
    OpenOptions::new()
        .read(true)
        .write(true)
        .open(agent_dir.join("lock"))
        .expect("open separate lock description")
}

pub(super) fn await_cold_storage(h: &mut Harness, agent: &AgentId) {
    drive_storage_until(h, |h| h.retired_agent_storage_is_cold(agent));
}

pub(super) fn drive_storage_until(h: &mut Harness, done: impl Fn(&Harness) -> bool) {
    let deadline = Instant::now() + WAIT_FOR_STORAGE;
    let mut served_clients = 0;
    h.observe_retired_storage();
    while !done(h) {
        let event = h.recv_event_until(deadline).expect("retirement completion");
        h.handle_runtime_event(event, &mut served_clients)
            .expect("runtime event");
        h.observe_retired_storage();
    }
}

fn await_durability(h: &Harness) {
    assert_eq!(
        h.session_runtime
            .persistence_owner
            .as_ref()
            .expect("managed persistence")
            .wait_for_latest_durability_for_test(WAIT_FOR_STORAGE),
        tau_core::DurabilityBarrierOutcome::Durable,
    );
}

pub(super) fn request_unload(h: &mut Harness, request: &UnloadSessionAgent) {
    h.handle_client_message(
        &crate::test_connection_id("operator"),
        HarnessInputMessage::UnloadSessionAgent(request.clone()),
    )
    .expect("operator unload request");
}

pub(super) fn intercept(
    h: &mut Harness,
    selectors: Vec<EventSelector>,
) -> Arc<Mutex<Vec<RoutedFrame>>> {
    let frames = connect_test_tool(h, "interceptor");
    h.handle_extension_event(
        "interceptor",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors,
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("register interception");
    frames
}

pub(super) fn reply(h: &mut Harness, replacement: Option<Event>) {
    h.handle_extension_event(
        "interceptor",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(replacement.map(Box::new)),
        })),
    )
    .expect("resolve interception");
}

pub(super) fn connect_operator(h: &mut Harness) -> Arc<Mutex<Vec<RoutedFrame>>> {
    connect_test_client_with_origin(
        h,
        "operator",
        tau_proto::ClientKind::Ui,
        ConnectionOrigin::Socket,
    )
}

pub(super) fn observe_facts(
    h: &mut Harness,
    selectors: Vec<EventSelector>,
) -> Arc<Mutex<Vec<RoutedFrame>>> {
    let frames = connect_test_client_with_origin(
        h,
        "observer",
        tau_proto::ClientKind::Ui,
        ConnectionOrigin::Socket,
    );
    h.handle_client_message(
        &crate::test_connection_id("observer"),
        HarnessInputMessage::Subscribe(Subscribe {
            historical_selectors: Vec::new(),
            live_selectors: selectors,
        }),
    )
    .expect("subscribe to live facts");
    drive_harness_until_history_complete(h);
    frames
}

fn live_facts(frames: &Arc<Mutex<Vec<RoutedFrame>>>) -> Vec<Event> {
    frames
        .lock()
        .expect("observer frames")
        .iter()
        .filter_map(|frame| match &frame.frame {
            HarnessOutputMessage::Deliver(delivery)
                if matches!(
                    delivery.event(),
                    Event::MessageDelivered(_)
                        | Event::MessageEdited(_)
                        | Event::MessageMoved(_)
                        | Event::MessageDeleted(_)
                        | Event::AgentMetadataSet(_)
                        | Event::AgentMetadataUnset(_)
                ) =>
            {
                Some(delivery.event().clone())
            }
            _ => None,
        })
        .collect()
}

fn assert_agent_stays_unloaded(h: &Harness, agent: &AgentId) {
    let registry = &h.agent_runtime.agent_registry;
    assert!(!registry.agent_routes.contains_key(agent));
    assert!(!registry.agents.contains_key(agent));
    assert!(!registry.roster_loaded.contains(agent));
    assert!(!registry.session_loaded.contains(agent));
    assert!(
        registry
            .agents
            .values()
            .all(|runtime| { runtime.dispatch.pending_message_wakes.is_empty() })
    );
    assert!(
        h.session_runtime
            .agent_store
            .agent_id_is_reserved(agent.as_str()),
        "unload and late facts must keep the saved identity reserved"
    );
}

/// Neither a refused writer recovery nor rejection of the actual membership
/// fact can leave a runtime or writer behind. A later explicit reload can
/// still commit and take ownership of the exact journal.
#[test]
fn retired_reload_adopts_the_writer_only_after_membership_commits() {
    let temp = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(temp.path()).expect("managed harness");
    let agent = create_saved_agent(&mut h);
    let dir = agent_dir(&h, &agent);
    let operator = connect_operator(&mut h);
    let unload = request(agent.clone());
    request_unload(&mut h, &unload);
    assert_eq!(
        directed_outcome(&operator, &unload),
        Some(UnloadSessionAgentOutcome::Unloaded)
    );
    await_cold_storage(&mut h, &agent);
    let observer = observe_facts(
        &mut h,
        vec![
            EventSelector::Exact(tau_proto::EventName::SESSION_AGENT_LOADED),
            EventSelector::Exact(tau_proto::EventName::HARNESS_NOTICE),
        ],
    );
    let interceptor = intercept(
        &mut h,
        vec![EventSelector::Exact(
            tau_proto::EventName::SESSION_AGENT_LOADED,
        )],
    );
    let live_load_count = || {
        observer
            .lock()
            .expect("observer frames")
            .iter()
            .filter(|frame| {
                matches!(peel_inner_event(&frame.frame),
                    Some(Event::SessionAgentLoaded(loaded)) if loaded.agent_id == agent)
            })
            .count()
    };
    let durable_load_count = |h: &Harness| {
        h.session_runtime
            .store
            .session_events("s1")
            .expect("session history")
            .iter()
            .filter(|record| {
                matches!(&record.event,
                    Event::SessionAgentLoaded(loaded) if loaded.agent_id == agent)
            })
            .count()
    };
    let assert_cold_and_unloaded = |h: &Harness| {
        assert_agent_stays_unloaded(h, &agent);
        assert!(!h.history_load_is_pending(&agent));
        assert!(
            !h.prompt_coordination
                .context_discovery
                .pending_agents
                .contains_key(&agent)
        );
        assert!(h.runtime_io.publication.pending_intercept.is_none());
        assert!(
            h.session_runtime
                .agent_store
                .managed_persistence_lease(&agent)
                .is_none()
        );
        #[cfg(target_os = "linux")]
        assert_eq!(descriptor_counts(&dir), (0, 0));
        assert_eq!(live_load_count(), 0);
        assert_eq!(durable_load_count(h), 1);
    };

    let competing = lock_file(&dir);
    competing
        .try_lock_exclusive()
        .expect("hold a competing lock while the worker attempts recovery");
    reload_runtime_with_incarnation(&mut h, &agent, 998);
    await_cold_storage(&mut h, &agent);
    assert!(
        observer
            .lock()
            .expect("observer frames")
            .iter()
            .any(|frame| {
                matches!(peel_inner_event(&frame.frame), Some(Event::HarnessNotice(notice))
            if notice.kind == tau_proto::notice_kind::HARNESS_FAILURE
                && notice.message.contains(agent.as_str()))
            })
    );
    drop(competing);
    assert_cold_and_unloaded(&h);

    let wait_for_load = |h: &mut Harness| {
        drive_storage_until(h, |_| {
            interceptor
                .lock()
                .expect("interceptor frames")
                .iter()
                .any(|frame| matches!(frame.frame, HarnessOutputMessage::InterceptRequest(_)))
        });
        let (event, persist) = intercepted_payload(&interceptor);
        assert!(persist, "intercept the durable load, not a restatement");
        assert!(matches!(event, Event::SessionAgentLoaded(loaded) if loaded.agent_id == agent));
        assert!(
            h.has_retired_agent(&agent),
            "parked load has not adopted the writer"
        );
        assert_eq!(live_load_count(), 0);
        assert_eq!(durable_load_count(h), 1);
    };
    reload_runtime_with_incarnation(&mut h, &agent, 999);
    wait_for_load(&mut h);
    reject_next_semantic_admission(&h);
    reply(&mut h, None);
    await_cold_storage(&mut h, &agent);
    assert_cold_and_unloaded(&h);
    lock_file(&dir)
        .try_lock_exclusive()
        .expect("rejected load relinquished the journal lock");

    interceptor.lock().expect("interceptor frames").clear();
    reload_runtime_with_incarnation(&mut h, &agent, 1000);
    wait_for_load(&mut h);
    reply(&mut h, None);
    drive_storage_until(&mut h, |h| !h.has_retired_agent(&agent));
    assert_eq!(live_load_count(), 1);
    assert_eq!(durable_load_count(&h), 2);
    #[cfg(target_os = "linux")]
    assert_eq!(descriptor_counts(&dir), (1, 1));
    assert_eq!(
        h.agent_runtime.agent_registry.agents[&agent]
            .identity
            .runtime_incarnation,
        1000
    );
    h.shutdown().expect("shutdown");
}

fn message_facts(agent: &AgentId) -> [Event; 4] {
    let publisher = MessagePublisherId::parse("retirement-bridge").expect("publisher id");
    let target = MessageAgentTarget::new(agent.as_str());
    let message_id = MessageFactId::new("late-message");
    let reference = MessageFactRef {
        publisher_extension_id: RawMessagePublisherId::new(publisher.as_str()),
        message_id: message_id.clone(),
    };
    [
        Event::MessageDelivered(MessageDelivered::new(
            publisher.clone(),
            target.clone(),
            message_id,
            MessageParty {
                stable_id: "external-sender".to_owned(),
                display_name: None,
                sender_auth: None,
                sender_trust: None,
            },
            None,
            "late delivery",
        )),
        Event::MessageEdited(MessageEdited::new(
            publisher.clone(),
            target.clone(),
            reference.clone(),
            None,
            None,
            "late edit",
        )),
        Event::MessageMoved(tau_proto::MessageMoved::new(
            publisher.clone(),
            target.clone(),
            reference.clone(),
            Some("old".into()),
            Some("new".into()),
        )),
        Event::MessageDeleted(MessageDeleted::new(
            publisher, target, reference, None, None,
        )),
    ]
}

/// Only committed operator unload releases the exact saved writer and lock.
/// Canonical late messages use that journal, never a route or session fallback.
#[test]
fn committed_unload_closes_only_target_and_late_messages_replay_cold() {
    let temp = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(temp.path()).expect("managed harness");
    let agent = create_saved_agent(&mut h);
    let other = create_saved_agent(&mut h);
    let dir = agent_dir(&h, &agent);
    #[cfg(target_os = "linux")]
    let other_dir = agent_dir(&h, &other);
    let frames = connect_operator(&mut h);
    let observer = observe_facts(
        &mut h,
        vec![
            EventSelector::Exact(tau_proto::EventName::MESSAGE_DELIVERED),
            EventSelector::Exact(tau_proto::EventName::MESSAGE_EDITED),
            EventSelector::Exact(tau_proto::EventName::MESSAGE_DELETED),
            EventSelector::Exact(tau_proto::EventName::MESSAGE_MOVED),
        ],
    );
    h.runtime_io.bus.set_protocol_version(
        &crate::test_connection_id("observer"),
        tau_proto::PROTOCOL_VERSION,
    );
    let older = connect_test_tool(&mut h, "older-observer");
    let older_id = crate::test_connection_id("older-observer");
    h.runtime_io
        .bus
        .set_protocol_version(&older_id, tau_proto::ProtocolVersion::new(29, 9));
    h.complete_subscription(
        &older_id,
        vec![],
        vec![EventSelector::Prefix("message.".into())],
    )
    .expect("subscribe older decoder");
    let _interceptor = intercept(
        &mut h,
        vec![EventSelector::Exact(
            tau_proto::EventName::SESSION_AGENT_UNLOADED,
        )],
    );
    await_durability(&h);
    #[cfg(target_os = "linux")]
    assert_eq!(descriptor_counts(&dir), (1, 1));
    #[cfg(target_os = "linux")]
    assert_eq!(descriptor_counts(&other_dir), (1, 1));
    assert!(lock_file(&dir).try_lock_exclusive().is_err());

    let mut unload = request(agent.clone());
    request_unload(&mut h, &unload);
    assert_eq!(directed_outcome(&frames, &unload), None);
    h.observe_retired_storage();
    assert!(!h.has_retired_agent(&agent));
    #[cfg(target_os = "linux")]
    assert_eq!(descriptor_counts(&dir), (1, 1));

    reject_next_semantic_admission(&h);
    reply(&mut h, None);
    assert_eq!(
        directed_outcome(&frames, &unload),
        Some(UnloadSessionAgentOutcome::TransitionRejected)
    );
    h.observe_retired_storage();
    assert!(!h.has_retired_agent(&agent));
    #[cfg(target_os = "linux")]
    assert_eq!(descriptor_counts(&dir), (1, 1));
    assert!(lock_file(&dir).try_lock_exclusive().is_err());

    unload.request_id = "committed-unload".to_owned();
    request_unload(&mut h, &unload);
    assert_eq!(directed_outcome(&frames, &unload), None);
    reply(&mut h, None);
    assert_eq!(
        directed_outcome(&frames, &unload),
        Some(UnloadSessionAgentOutcome::Unloaded)
    );
    assert!(h.has_retired_agent(&agent));
    await_cold_storage(&mut h, &agent);
    #[cfg(target_os = "linux")]
    assert_eq!(descriptor_counts(&dir), (0, 0));
    #[cfg(target_os = "linux")]
    assert_eq!(descriptor_counts(&other_dir), (1, 1));
    assert_agent_stays_unloaded(&h, &agent);
    h.config.agent_id_template = agent.to_string();
    let role = h.config.selected_role.clone();
    assert_ne!(h.mint_available_agent_id_for_role(&role), agent.as_str());

    let facts = message_facts(&agent);
    let source = crate::harness::harness_connection_id();
    let competing = lock_file(&dir);
    competing
        .try_lock_exclusive()
        .expect("retired lock is free while harness is alive");
    let original_journal = fs::read(dir.join("events.cbor")).expect("read agent journal");
    h.publish_event(Some(source), facts[0].clone());
    await_cold_storage(&mut h, &agent);
    assert!(!event_log_events(&h).contains(&facts[0]));
    assert!(live_facts(&observer).is_empty());
    assert_eq!(
        fs::read(dir.join("events.cbor")).expect("read locked journal"),
        original_journal
    );
    assert_agent_stays_unloaded(&h, &agent);
    drop(competing);

    connect_ready_message_publisher(&mut h, "bridge", "retirement-bridge");
    for fact in facts.clone() {
        let publisher = RawMessagePublisherId::new("retirement-bridge");
        let reported = match fact {
            Event::MessageDelivered(fact) => {
                Event::MessageDeliveredReported(fact.with_publisher(publisher))
            }
            Event::MessageEdited(fact) => {
                Event::MessageEditedReported(fact.with_publisher(publisher))
            }
            Event::MessageMoved(fact) => {
                Event::MessageMovedReported(fact.with_publisher(publisher))
            }
            Event::MessageDeleted(fact) => {
                Event::MessageDeletedReported(fact.with_publisher(publisher))
            }
            _ => unreachable!("message fixture"),
        };
        h.handle_extension_event_inner_with_persist(
            &crate::test_connection_id("bridge"),
            reported,
            Some(false),
        )
        .expect("configured report intake");
    }
    await_cold_storage(&mut h, &agent);
    #[cfg(target_os = "linux")]
    assert_eq!(descriptor_counts(&dir), (0, 0));
    assert_eq!(live_facts(&observer), facts);
    let older_frames = older.lock().expect("older decoder");
    assert!(
        older_frames
            .iter()
            .any(|r| matches!(peel_inner_event(&r.frame), Some(Event::MessageDeleted(_))))
    );
    assert!(!older_frames.iter().any(|r| matches!(
        peel_inner_event(&r.frame),
        Some(Event::MessageMoved(_) | Event::MessageMovedReported(_))
    )));
    drop(older_frames);
    await_durability(&h);
    let replay = AgentStore::open_lazy(h.session_runtime.agent_store.agents_dir())
        .expect("independent cold reader")
        .agent_events(agent.as_str())
        .expect("replay retired journal");
    assert_eq!(
        replay
            .iter()
            .filter(|record| facts.contains(&record.event))
            .map(|record| record.event.clone())
            .collect::<Vec<_>>(),
        facts,
    );
    let session = h
        .session_runtime
        .store
        .session_events("s1")
        .expect("session history");
    assert_eq!(
        session
            .iter()
            .filter(|record| matches!(
                &record.event, Event::SessionAgentUnloaded(unloaded) if unloaded.agent_id == agent
            ))
            .count(),
        1,
    );
    assert!(!session.iter().any(|record| facts.contains(&record.event)));
    assert_agent_stays_unloaded(&h, &agent);
    let sent = sender_fact(&agent, other);
    h.publish_event(Some(source), sent.clone());
    let agents_dir = h.session_runtime.agent_store.agents_dir().to_owned();
    h.shutdown().expect("shutdown");
    let shutdown_replay = AgentStore::open_lazy(agents_dir)
        .expect("cold store")
        .agent_events(&agent)
        .expect("journal");
    assert_eq!(
        shutdown_replay
            .iter()
            .filter(|record| record.event == sent)
            .count(),
        1,
        "shutdown settles a resolved sender projection in its original journal"
    );
}

fn sender_fact(agent: &AgentId, other: AgentId) -> Event {
    Event::AgentMessageSent(tau_proto::AgentMessageSent {
        peer_address: None,
        review_recipient: None,
        message_id: "late-sent".parse().expect("valid message ID"),
        sender_id: agent.clone(),
        recipient: tau_proto::AgentMessageRecipient::Agent { agent_id: other },
        kind: tau_proto::AgentMessageKind::Message,
        sender_notice: None,
        message: "sender projection".to_owned().into(),
    })
}

fn metadata_set(agent: &AgentId, key: &str) -> Event {
    Event::AgentMetadataSet(AgentMetadataSet {
        agent_id: agent.clone(),
        key: AgentMetadataKey::new(key),
        value: CborValue::Text("test value".to_owned()),
        mutation_id: None,
        inheritable: false,
    })
}

fn metadata_unset(agent: &AgentId, key: &str) -> Event {
    Event::AgentMetadataUnset(AgentMetadataUnset {
        agent_id: agent.clone(),
        key: AgentMetadataKey::new(key),
    })
}

/// A syntactically valid uncorrelated rewrite to a locked retired journal is
/// rejected at commit; only a malformed rewrite falls back to the original.
#[test]
fn locked_retired_metadata_target_rejects_direct_and_retargeted_facts() {
    check_locked_metadata_target(false);
}

#[test]
fn resumed_locked_metadata_target_rejects_direct_and_retargeted_facts() {
    check_locked_metadata_target(true);
}

fn check_locked_metadata_target(resume: bool) {
    let temp = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(temp.path()).expect("managed harness");
    let live = create_saved_agent(&mut h);
    let retired = create_saved_agent(&mut h);
    let frames = connect_operator(&mut h);
    let unload = request(retired.clone());
    request_unload(&mut h, &unload);
    assert_eq!(
        directed_outcome(&frames, &unload),
        Some(UnloadSessionAgentOutcome::Unloaded)
    );
    await_cold_storage(&mut h, &retired);
    if resume {
        h.shutdown().expect("shutdown");
        drop(h);
        h = quiet_provider_harness_with_start_reason(
            temp.path(),
            tau_proto::SessionStartReason::Resume,
        )
        .expect("resume");
    }
    let settle = |h: &mut Harness| {
        drive_storage_until(h, |h| {
            !h.has_retired_agent(&retired) || h.retired_agent_storage_is_cold(&retired)
        });
    };
    let observer = observe_facts(
        &mut h,
        vec![
            EventSelector::Exact(tau_proto::EventName::AGENT_METADATA_SET),
            EventSelector::Exact(tau_proto::EventName::AGENT_METADATA_UNSET),
        ],
    );

    let live_journal = agent_dir(&h, &live).join("events.cbor");
    let retired_dir = agent_dir(&h, &retired);
    let retired_journal = retired_dir.join("events.cbor");
    let competing = lock_file(&retired_dir);
    competing
        .try_lock_exclusive()
        .expect("hold retired agent's separate lock");
    await_durability(&h);
    let live_before = fs::read(&live_journal).expect("read live journal");
    let retired_before = fs::read(&retired_journal).expect("read retired journal");

    let sender =
        connect_ready_configured_extension(&mut h, "writer", "writer", tau_proto::ClientKind::Tool);
    let Event::AgentMetadataSet(mut set) = metadata_set(&retired, "correlated") else {
        unreachable!()
    };
    set.mutation_id = Some(tau_proto::AgentMetadataMutationId::parse("locked").expect("token"));
    h.handle_extension_event_inner(
        &crate::test_connection_id("writer"),
        Event::AgentMetadataSetRequest(set),
    )
    .expect("request");
    settle(&mut h);
    assert!(sender.lock().expect("frames").iter().any(|item| matches!(&item.frame,
        HarnessOutputMessage::AgentMetadataSetRejected(r) if r.agent_id == retired && r.mutation_id.as_str() == "locked" && r.error.contains("failed to access unloaded agent"))));

    h.publish_event(None, metadata_set(&retired, "direct"));
    h.publish_event(None, metadata_unset(&retired, "direct"));
    let interceptor = intercept(
        &mut h,
        vec![
            EventSelector::Exact(tau_proto::EventName::AGENT_METADATA_SET),
            EventSelector::Exact(tau_proto::EventName::AGENT_METADATA_UNSET),
        ],
    );
    for original in [
        metadata_set(&live, "rewrite"),
        metadata_unset(&live, "rewrite"),
    ] {
        let replacement = match &original {
            Event::AgentMetadataSet(_) => metadata_set(&retired, "rewrite"),
            _ => metadata_unset(&retired, "rewrite"),
        };
        interceptor.lock().expect("interceptor frames").clear();
        h.publish_event(None, original.clone());
        assert_eq!(intercepted_payload(&interceptor).0, original);
        reply(&mut h, Some(replacement));
    }

    settle(&mut h);
    assert!(live_facts(&observer).is_empty());
    await_durability(&h);
    assert_eq!(
        fs::read(&live_journal).expect("read live journal"),
        live_before
    );
    assert_eq!(
        fs::read(&retired_journal).expect("read retired journal"),
        retired_before
    );
    assert!(
        !h.session_runtime
            .store
            .session_events("s1")
            .expect("session history")
            .iter()
            .any(|record| matches!(
                record.event,
                Event::AgentMetadataSet(_) | Event::AgentMetadataUnset(_)
            ))
    );
    assert_agent_stays_unloaded(&h, &retired);

    let original = metadata_set(&live, "valid-original");
    h.publish_event(None, original.clone());
    reply(&mut h, Some(metadata_set(&retired, "")));
    assert_eq!(live_facts(&observer), [original]);
    drop(competing);
    h.handle_disconnect(&crate::test_connection_id("interceptor"));

    let accepted = [
        metadata_set(&retired, "cold"),
        metadata_unset(&retired, "cold"),
    ];
    for event in &accepted {
        h.publish_event(None, event.clone());
    }
    if resume {
        // A pending metadata write cannot claim unrelated sender facts.
        let sent = sender_fact(&retired, live.clone());
        h.publish_event(None, sent.clone());
        assert!(
            h.session_runtime
                .store
                .session_events("s1")
                .expect("session history")
                .iter()
                .any(|record| record.event == sent)
        );
    }
    settle(&mut h);
    assert_eq!(&live_facts(&observer)[1..], accepted.as_slice());
    await_durability(&h);
    let replay = AgentStore::open_lazy(h.session_runtime.agent_store.agents_dir())
        .expect("independent cold reader")
        .agent_events(retired.as_str())
        .expect("replay retired metadata");
    assert_eq!(
        replay
            .iter()
            .filter(|record| matches!(
                record.event,
                Event::AgentMetadataSet(_) | Event::AgentMetadataUnset(_)
            ))
            .map(|record| record.event.clone())
            .collect::<Vec<_>>(),
        accepted,
    );
    assert_agent_stays_unloaded(&h, &retired);
    h.shutdown().expect("shutdown");
}

/// A fact queued for the first retiring writer cannot jump ahead of another
/// agent's already-scheduled release, even when that fact needs a fresh lock.
#[test]
fn pending_agent_unload_makes_progress_before_hot_writer_reopens() {
    let temp = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(temp.path()).expect("managed harness");
    let mut agents = [create_saved_agent(&mut h), create_saved_agent(&mut h)];
    agents.sort();
    let [hot, other] = agents;
    let frames = connect_operator(&mut h);
    let observer = observe_facts(
        &mut h,
        vec![EventSelector::Exact(
            tau_proto::EventName::AGENT_METADATA_SET,
        )],
    );
    for id in [&hot, &other] {
        let unload = request(id.clone());
        request_unload(&mut h, &unload);
        assert_eq!(
            directed_outcome(&frames, &unload),
            Some(UnloadSessionAgentOutcome::Unloaded)
        );
    }
    h.observe_retired_storage(); // Start the first release.
    let fact = metadata_set(&hot, "during-release");
    h.publish_event(None, fact.clone());
    let deadline = Instant::now() + WAIT_FOR_STORAGE;
    let mut served_clients = 0;
    while !h.retired_agent_storage_is_cold(&other) {
        let event = h
            .recv_event_until(deadline)
            .expect("second writer retirement");
        h.handle_runtime_event(event, &mut served_clients)
            .expect("progress");
    }
    assert!(
        !live_facts(&observer).contains(&fact),
        "the pending release must precede the next recovery"
    );
    await_cold_storage(&mut h, &hot);
    assert!(live_facts(&observer).contains(&fact));
}

/// A subscriber can reconcile live rows with both attach and load replay
/// without comparing timestamps or projected payloads.
#[test]
fn reload_replays_original_agent_observation() {
    let temp = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(temp.path()).expect("managed harness");
    let agent = create_saved_agent(&mut h);
    let frames = connect_operator(&mut h);
    let selectors = vec![
        EventSelector::Exact(tau_proto::EventName::AGENT_DISPLAY_NAME_SET),
        EventSelector::Exact(tau_proto::EventName::MESSAGE_DELIVERED),
    ];
    let subscribe = |h: &mut Harness| {
        h.complete_subscription(
            &crate::test_connection_id("operator"),
            selectors.clone(),
            selectors.clone(),
        )
        .expect("subscribe operator");
        drive_harness_until_history_complete(h);
    };
    subscribe(&mut h);
    h.publish_event(
        Some(crate::harness::harness_connection_id()),
        Event::AgentDisplayNameSet(tau_proto::AgentDisplayNameSet {
            agent_id: agent.clone(),
            display_name: "Helper".to_owned(),
        }),
    );
    subscribe(&mut h);
    request_unload(&mut h, &request(agent.clone()));
    await_cold_storage(&mut h, &agent);
    let late = message_facts(&agent)[0].clone();
    h.publish_event(Some(crate::harness::harness_connection_id()), late.clone());
    await_cold_storage(&mut h, &agent);
    reload_runtime_with_incarnation(&mut h, &agent, 1000);
    drive_storage_until(&mut h, |h| !h.has_retired_agent(&agent));
    let occurrences = |name| {
        frames
            .lock()
            .expect("operator frames")
            .iter()
            .filter_map(|frame| {
                let HarnessOutputMessage::Deliver(delivery) = &frame.frame else {
                    return None;
                };
                (delivery.event.name() == name).then(|| {
                    (
                        delivery.replay,
                        delivery.agent_observation.expect("journal occurrence"),
                    )
                })
            })
            .collect::<Vec<_>>()
    };
    let seen = occurrences(tau_proto::EventName::AGENT_DISPLAY_NAME_SET);
    let occurrence = seen[0].1;
    assert_eq!(
        seen,
        [(false, occurrence), (true, occurrence), (true, occurrence)]
    );
    let seen = occurrences(tau_proto::EventName::MESSAGE_DELIVERED);
    assert_eq!(seen, [(false, seen[0].1), (true, seen[0].1)]);
}
