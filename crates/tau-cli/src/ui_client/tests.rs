use super::*;

#[test]
fn ui_session_admission_preserves_read_timeout() {
    struct TimedOutReader;

    impl Read for TimedOutReader {
        fn read(&mut self, _buffer: &mut [u8]) -> io::Result<usize> {
            Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "UI request deadline elapsed",
            ))
        }
    }

    let mut reader = PeerInputReader::new(TimedOutReader);
    let session_id = "session".parse().expect("session");
    let error = verify_ui_session_admission(&mut reader, &session_id)
        .expect_err("admission must fail without an acknowledgement");

    assert_eq!(error.kind(), io::ErrorKind::TimedOut);
}

#[test]
fn ui_session_admission_timeout_shuts_down_silent_socket() {
    let (client, mut peer) = UnixStream::pair().expect("socket pair");
    peer.set_read_timeout(Some(Duration::from_secs(2)))
        .expect("test peer read timeout");
    let reader = PeerInputReader::new(
        Box::new(client.try_clone().expect("reader socket")) as Box<dyn Read + Send>
    );
    let result = await_ui_session_admission_with_version(
        reader,
        "session".parse().expect("session"),
        Some(client.try_clone().expect("shutdown socket")),
        Duration::from_millis(20),
    );
    let Err(error) = result else {
        panic!("silent peer must not be admitted");
    };
    assert_eq!(error.kind(), io::ErrorKind::TimedOut);

    // Keep the client descriptor open: only shutdown can give the peer EOF.
    assert_eq!(peer.read(&mut [0]).expect("peer must observe shutdown"), 0);
    drop(client);
}

/// Keeps the chat subscription explicit and excludes peer draft-liveness facts,
/// which must never become another terminal's editable prompt state.
#[test]
fn chat_subscription_excludes_peer_drafts_and_unhandled_payloads() {
    let HarnessInputMessage::Subscribe(subscription) = chat_subscribe_message() else {
        panic!("chat subscription must produce Subscribe")
    };
    for selectors in [
        subscription.historical_selectors,
        subscription.live_selectors,
    ] {
        assert!(
            selectors
                .iter()
                .all(|selector| matches!(selector, EventSelector::Exact(_))),
            "chat must subscribe only to exact event names: {selectors:?}"
        );
        for event in [
            EventName::AGENT_PROMPT_STARTED,
            EventName::TOOL_RESULT_DISPLAY,
            EventName::TOOL_BACKGROUND_RESULT_DISPLAY,
        ] {
            assert!(selectors.contains(&EventSelector::Exact(event)));
        }
        for event in [
            EventName::AGENT_PROMPT_CREATED,
            EventName::PROVIDER_TOOL_RESULT,
            EventName::TOOL_RESULT,
            EventName::TOOL_BACKGROUND_RESULT,
            EventName::AGENT_STATE,
            EventName::UI_PROMPT_DRAFT,
        ] {
            assert!(!selectors.contains(&EventSelector::Exact(event)));
        }
    }
}

/// Manual-compaction lifecycle facts must reach the interactive renderer
/// through both live delivery and durable historical catch-up.
#[test]
fn chat_subscription_includes_manual_compaction_lifecycle() {
    let HarnessInputMessage::Subscribe(subscription) = chat_subscribe_message() else {
        panic!("chat subscription must produce Subscribe")
    };
    for event in [
        EventName::AGENT_MANUAL_COMPACTION_REQUESTED,
        EventName::AGENT_STANDALONE_COMPACTION_STARTED,
        EventName::AGENT_STANDALONE_COMPACTION_FAILED,
        EventName::AGENT_COMPACTED,
        EventName::AGENT_INFERENCE_DISPATCH_STARTED,
    ] {
        let selector = EventSelector::Exact(event);
        assert!(subscription.historical_selectors.contains(&selector));
        assert!(subscription.live_selectors.contains(&selector));
    }
}

/// The daemon-attached renderer must receive the transient terminal that
/// retires a committed acceptance whose startup never reached membership.
#[test]
fn chat_subscription_includes_agent_start_failure_terminal() {
    let HarnessInputMessage::Subscribe(subscription) = chat_subscribe_message() else {
        panic!("chat subscription must produce Subscribe")
    };
    let selector = EventSelector::Exact(EventName::AGENT_START_FAILED);
    assert!(subscription.live_selectors.contains(&selector));
    assert!(subscription.historical_selectors.contains(&selector));
}

/// Live shell traffic is endpoint-owned; only legacy completed facts are
/// selected from historical journals.
#[test]
fn chat_subscription_includes_shell_reconciliation_events() {
    let HarnessInputMessage::Subscribe(subscription) = chat_subscribe_message() else {
        panic!("chat subscription must produce Subscribe")
    };
    for event in [
        EventName::UI_SHELL_COMMAND,
        EventName::SHELL_COMMAND_PROGRESS,
    ] {
        let selector = EventSelector::Exact(event);
        assert!(!subscription.historical_selectors.contains(&selector));
        assert!(!subscription.live_selectors.contains(&selector));
    }
    let terminal = EventSelector::Exact(EventName::SHELL_COMMAND_FINISHED);
    assert!(subscription.historical_selectors.contains(&terminal));
    assert!(!subscription.live_selectors.contains(&terminal));
    let reply = EventSelector::Exact(tau_shell_interaction::REPLY_EVENT.parse().expect("event"));
    assert!(subscription.live_selectors.contains(&reply));
    assert!(!subscription.historical_selectors.contains(&reply));
    assert!(
        subscription
            .historical_selectors
            .contains(&EventSelector::Exact(
                EventName::AGENT_PASSIVE_CONTEXT_APPENDED
            ))
    );
}

/// Ensures chat reconstructs pending tools from durable dispatched starts and
/// never subscribes to pre-dispatch requests.
#[test]
fn chat_subscription_keeps_runtime_side_effects_live_only() {
    let HarnessInputMessage::Subscribe(subscription) = chat_subscribe_message() else {
        panic!("chat subscription must produce Subscribe")
    };
    let request = EventSelector::Exact(EventName::TOOL_REQUEST);
    assert!(!subscription.historical_selectors.contains(&request));
    assert!(!subscription.live_selectors.contains(&request));

    let started = EventSelector::Exact(EventName::TOOL_STARTED);
    assert!(subscription.historical_selectors.contains(&started));
    assert!(subscription.live_selectors.contains(&started));

    let prompt_failed = EventSelector::Exact(EventName::AGENT_PROMPT_FAILED);
    assert!(!subscription.historical_selectors.contains(&prompt_failed));
    assert!(subscription.live_selectors.contains(&prompt_failed));
    let prompt_rejected = EventSelector::Exact(EventName::AGENT_PROMPT_REJECTED);
    assert!(!subscription.historical_selectors.contains(&prompt_rejected));
    assert!(subscription.live_selectors.contains(&prompt_rejected));

    for event in [
        EventName::AGENT_PROMPT_TERMINATED,
        EventName::AGENT_PROMPT_RECALLED,
        EventName::AGENT_RUNTIME_UNAVAILABLE,
        EventName::PROVIDER_PROMPT_SUBMITTED,
        EventName::PROVIDER_RESPONSE_UPDATED,
        EventName::TOOL_PROGRESS,
        EventName::TERM_OSC1337_SET_USER_VAR,
        EventName::TERM_BELL,
    ] {
        let selector = EventSelector::Exact(event);
        assert!(!subscription.historical_selectors.contains(&selector));
        assert!(subscription.live_selectors.contains(&selector));
    }

    // A durable prompt start contributes historical metadata such as the
    // compaction archive locator, without restoring prompt activity.
    let prompt_started = EventSelector::Exact(EventName::AGENT_PROMPT_STARTED);
    assert!(subscription.historical_selectors.contains(&prompt_started));
    assert!(subscription.live_selectors.contains(&prompt_started));

    for event in [
        EventName::PROVIDER_RESPONSE_FINISHED,
        EventName::AGENT_EXEC_FINAL,
        EventName::TOOL_RESULT_DISPLAY,
        EventName::TOOL_BACKGROUND_RESULT_DISPLAY,
        EventName::TOOL_ERROR,
        // These transient event names also identify current-state snapshots.
        EventName::AGENT_PROMPT_QUEUED,
        EventName::AGENT_STATS_UPDATED,
        EventName::AGENT_WATCHES_UPDATED,
    ] {
        let selector = EventSelector::Exact(event);
        assert!(subscription.historical_selectors.contains(&selector));
        assert!(subscription.live_selectors.contains(&selector));
    }
}

/// Keeps provider errors available for cold-attach normalization without
/// delivering their ignored live form, while canonical tool errors remain live.
#[test]
fn chat_subscription_keeps_provider_tool_errors_historical_only() {
    let HarnessInputMessage::Subscribe(subscription) = chat_subscribe_message() else {
        panic!("chat subscription must produce Subscribe")
    };
    let provider_error = EventSelector::Exact(EventName::PROVIDER_TOOL_ERROR);
    let tool_error = EventSelector::Exact(EventName::TOOL_ERROR);

    assert!(subscription.historical_selectors.contains(&provider_error));
    assert!(!subscription.live_selectors.contains(&provider_error));
    assert!(subscription.historical_selectors.contains(&tool_error));
    assert!(subscription.live_selectors.contains(&tool_error));
}

/// Generic UI subscription construction remains capable of requesting
/// `tool.request`; only the interactive chat allow-list drops the event.
#[test]
fn generic_ui_subscription_preserves_tool_request() {
    let request = EventSelector::Exact(EventName::TOOL_REQUEST);
    let HarnessInputMessage::Subscribe(subscription) = subscribe_message(vec![request.clone()])
    else {
        panic!("generic subscription must produce Subscribe")
    };

    assert_eq!(
        subscription.historical_selectors,
        std::slice::from_ref(&request)
    );
    assert_eq!(subscription.live_selectors, [request]);
}
