//! Real harness scheduling boundaries formerly owned by the provider runtime.

mod cooldown;
mod model_selection;
mod recovery_boundaries;
mod terminal_continuations;

use std::collections::HashSet;

use super::*;

/// Waiting on one provider's Ready must not starve another agent's committed
/// message activation in the global queue drain.
#[test]
fn pending_admission_does_not_block_independent_message_activation() {
    let temp = TempDir::new().expect("temp");
    let mut f = PolicyHarness::new(temp.path());
    let frames = connect_ready_configured_extension(
        &mut f.h,
        "independent-provider",
        "independent-provider",
        tau_proto::ClientKind::Provider,
    );
    let source = crate::test_connection_id("independent-provider");
    f.h.extensions
        .entries
        .get_mut(&source)
        .expect("provider")
        .peer_capabilities
        .insert(tau_proto::PeerCapability::ProviderAttemptAdmission);
    let model: tau_proto::ModelId = "independent/model".into();
    f.h.process_provider_profile_epoch(
        &source,
        tau_proto::ProviderProfileEpochReport {
            provider: model.provider.clone(),
            profile_epoch: 1,
        },
    );
    let mut info = f.h.provider_runtime.model_info[&tau_proto::ModelId::from("test/model")].clone();
    info.id = model.clone();
    f.h.provider_runtime.model_info.insert(model.clone(), info);
    f.h.provider_runtime
        .model_routes
        .insert(model.clone(), source.clone());
    let mut owners = Vec::new();
    for name in ["first", "second"] {
        let cid = f.h.create_durable_user_agent(
            f.h.session_runtime.current_session_id.clone(),
            &f.h.config.selected_role.clone(),
        );
        let agent_id = durable_agent_id_for_conversation(&f.h, &cid);
        f.h.set_agent_turn_state(
            &cid,
            AgentTurnState::AgentThinking {
                agent_prompt_id: test_agent_prompt_id(format!("hold-{name}")),
            },
        );
        f.h.publish_for_agent(
            &cid,
            Event::AgentMessageReceived(tau_proto::AgentMessageReceived {
                delivery_delay: None,
                peer_address: None,
                intended_recipient: None,
                route_request: None,
                peer_review: None,
                message_id: tau_proto::AgentMessageId::parse(format!("admission-{name}"))
                    .expect("message id"),
                sender_id: crate::parse_agent_id("manager"),
                sender_session_id: None,
                cli_origin: None,
                recipient_id: agent_id,
                kind: tau_proto::AgentMessageKind::Message,
                watch_provider_status: None,
                watch_work_status: None,
                watch_long_wait: None,
                watch_lifecycle: None,
                sender_notice: None,
                recipient_notice: None,
                message: "independent work".into(),
            }),
        );
        owners.push(cid);
    }
    for cid in &owners {
        f.h.set_agent_turn_state(cid, AgentTurnState::Idle);
    }
    let waiting = f.h.next_runnable_agent(None).expect("runnable").agent_id;
    let independent = owners
        .into_iter()
        .find(|cid| *cid != waiting)
        .expect("peer");
    f.h.agent_runtime
        .agent_registry
        .agents
        .get_mut(&waiting)
        .expect("agent")
        .identity
        .model_override = Some("test/model".into());
    f.h.agent_runtime
        .agent_registry
        .agents
        .get_mut(&independent)
        .expect("agent")
        .identity
        .model_override = Some(model);
    f.h.try_advance_queue();
    let waiting_request = f.request(&waiting);
    let request = f.request(&independent);
    for stage in [
        tau_proto::ProviderAttemptAdmissionStage::Prepared,
        tau_proto::ProviderAttemptAdmissionStage::Ready,
    ] {
        report_admission(&mut f.h, &source, &request, 1, stage);
    }
    assert!(frames.lock().expect("frames").iter().any(|frame| matches!(
        peel_inner_event(&frame.frame),
        Some(Event::AgentProviderAttemptExecuteRequested(execute))
            if execute.prompt.agent_prompt_id == request.agent_prompt_id
    )));
    assert!(f.executions(&waiting).is_empty());
    assert_eq!(
        f.request(&waiting).admission_id,
        waiting_request.admission_id
    );
    f.admit(&waiting_request);
    assert_eq!(f.executions(&waiting).len(), 1);
    f.h.shutdown().expect("shutdown");
}

/// Successful probes and profile replacement release peers with positive local
/// jitter, retain longer independent bounds, and reject the released Ready.
#[test]
fn cooldown_release_spreads_peers_and_retains_independent_deadlines() {
    for profile_replacement in [false, true] {
        let temp = TempDir::new().expect("temp");
        let mut f = PolicyHarness::new(temp.path());
        let owner = f.ordinary();
        let first = f.request(&owner);
        f.admit(&first);
        let delayed = f.ordinary();
        let delayed_first = f.request(&delayed);
        f.admit(&delayed_first);
        f.fail(
            &first,
            tau_proto::ProviderRetryCategory::Throttle,
            Some(600_000),
        );
        assert!(f.h.retry_provider_attempt_now(&owner, Some(&first.agent_prompt_id)));
        let probe = f.request(&owner);
        f.admit(&probe);
        let mut peers: Vec<_> = (0..3)
            .map(|_| {
                let cid = f.ordinary();
                let request = f.request(&cid);
                f.admit(&request);
                assert!(f.released(&request));
                (cid, request)
            })
            .collect();
        f.fail(
            &delayed_first,
            tau_proto::ProviderRetryCategory::Transport,
            None,
        );
        make_retry_due(&mut f.h, &delayed);
        let delayed_request = f.request(&delayed);
        f.admit(&delayed_request);
        let independent_due = Instant::now() + Duration::from_secs(60);
        f.h.prompt_coordination
            .provider_admission
            .retries
            .get_mut(&delayed)
            .expect("independent retry")
            .due = independent_due;
        let before = Instant::now();
        if profile_replacement {
            f.h.process_provider_profile_epoch(
                &f.source,
                tau_proto::ProviderProfileEpochReport {
                    provider: tau_proto::ProviderName::new("test"),
                    profile_epoch: 2,
                },
            );
        } else {
            f.succeed(&owner);
        }
        let after = Instant::now();
        assert_eq!(f.deadline(&delayed), independent_due);
        assert_eq!(
            f.request(&delayed).admission_id,
            delayed_request.admission_id
        );
        peers.sort_by_key(|(cid, _)| f.deadline(cid));
        let mut offsets = HashSet::new();
        for (cid, parked) in peers {
            let jitter = Duration::from_millis(
                1 + tau_provider::retry_policy::stable_retry_hash(
                    parked.episode_id.as_str(),
                    u64::from(parked.attempt.get()),
                ) % 5_000,
            );
            offsets.insert(jitter);
            let due = f.deadline(&cid);
            assert!(due >= before + jitter && due <= after + jitter);
            f.stage(&parked, tau_proto::ProviderAttemptAdmissionStage::Ready);
            assert!(f.executions(&cid).is_empty());
            assert_eq!(f.request(&cid).admission_id, parked.admission_id);
            f.h.process_provider_retry_deadlines(due);
            let refreshed = f.request(&cid);
            assert_ne!(refreshed.admission_id, parked.admission_id);
            for stage in [
                tau_proto::ProviderAttemptAdmissionStage::Prepared,
                tau_proto::ProviderAttemptAdmissionStage::Ready,
            ] {
                report_admission(
                    &mut f.h,
                    &f.source,
                    &refreshed,
                    if profile_replacement { 2 } else { 1 },
                    stage,
                );
            }
            assert_eq!(f.executions(&cid).len(), 1);
        }
        assert!(
            offsets.len() > 1,
            "distinct prompts must not release as one herd"
        );
        f.h.shutdown().expect("shutdown");
    }
}

/// Failed usage is normalized with the captured dispatch price, charged once,
/// and never replaced by provider-supplied session totals.
#[test]
fn finite_failure_preserves_normalized_accounting_and_unknown_absence() {
    for known in [false, true] {
        let temp = TempDir::new().expect("temp");
        let mut f = PolicyHarness::new(temp.path());
        let cid = f.ordinary();
        let request = f.request(&cid);
        f.admit(&request);
        let report = tau_proto::ProviderAttemptFailedReport {
            incomplete_thinking: false,
            dispatch_to_first_semantic_us: None,
            agent_prompt_id: request.agent_prompt_id.clone(),
            agent_id: request.agent_id.clone(),
            category: tau_proto::ProviderRetryCategory::Transport,
            retry_after_millis: None,
            error: None,
            usage: known.then_some(tau_proto::ProviderTokenUsage {
                model: Some("wrong/model".into()),
                prompt_sent_tokens: 100,
                prompt_cached_tokens: 2,
                prompt_cache_read_ceiling_tokens: Some(5),
                cache: Some(Box::new(tau_proto::ProviderCacheUsage {
                    read_tokens: Some(30),
                    write_tokens: Some(500),
                    miss_tokens: Some(900),
                    ..Default::default()
                })),
                response_received_tokens: 7,
            }),
            backend: None,
            provider_response_id: Some("accounting-only-id".into()),
            ws_pool_delta: Some(tau_proto::WsPoolDelta {
                upgrades: 1,
                silent_reconnects: 0,
            }),
        };
        f.h.handle_extension_event_inner(
            &f.source,
            Event::ProviderAttemptFailedReported(report.clone()),
        )
        .expect("failure");
        let failed =
            f.h.session_runtime
                .agent_store
                .agent(request.agent_id.as_str())
                .expect("tree")
                .provider_attempt_failure(&request.agent_prompt_id)
                .expect("canonical");
        assert_eq!(failed.usage.is_some(), known);
        assert_eq!(failed.estimated_api_cost_increment.is_some(), known);
        assert_eq!(failed.ws_pool_delta.as_ref().expect("pool").upgrades, 1);
        if let Some(usage) = &failed.usage {
            assert_eq!(usage.model.as_ref(), Some(&request.model));
            assert_eq!(usage.prompt_cached_tokens, 30);
            assert_eq!(usage.prompt_cache_read_ceiling_tokens, None);
            assert_eq!(
                failed.estimated_api_cost_increment,
                Some(tau_proto::EstimatedApiCost::for_usage(
                    usage,
                    failed.estimated_api_cost_rates.expect("captured price"),
                ))
            );
        }
        let totals =
            f.h.session_runtime
                .current_session_state
                .token_usage
                .clone();
        assert_eq!(totals.total.sent_tokens, if known { 100 } else { 0 });
        assert_eq!(totals.total.cached_tokens, if known { 30 } else { 0 });
        assert_eq!(totals.total.received_tokens, if known { 7 } else { 0 });
        f.h.process_provider_attempt_failure(&f.source, report, Some(cid.clone()));
        assert_eq!(
            f.h.session_runtime.current_session_state.token_usage,
            totals
        );
        assert_eq!(
            event_log_count(&f.h, |event| matches!(
                event,
                Event::ProviderAttemptFailed(_)
            )),
            1
        );
        f.h.shutdown().expect("shutdown");
    }
}

/// A report admitted before a competing terminal cannot resurrect its owner
/// when delayed interception releases it after completion or cancellation.
#[test]
fn admitted_failure_after_canonical_terminal_cannot_recreate_retry_debt() {
    for canceled in [false, true] {
        let temp = TempDir::new().expect("temp");
        let mut f = PolicyHarness::new(temp.path());
        let cid = f.ordinary();
        let request = f.request(&cid);
        f.admit(&request);
        let prompt = f.executions(&cid).pop().expect("executed");
        if canceled {
            f.h.handle_cancel_prompt(
                crate::harness::harness_connection_id(),
                &tau_proto::UiCancelPrompt {
                    session_id: test_session_id("s1"),
                    target_agent_id: Some(prompt.agent_id.clone()),
                    agent_prompt_id: Some(prompt.agent_prompt_id.clone()),
                },
            );
        } else {
            let terminal = standalone_compaction_success_response(&prompt, "done");
            f.h.handle_extension_event_inner(
                &f.source,
                Event::ProviderResponseFinishedReported(terminal.into()),
            )
            .expect("terminal");
        }
        f.h.process_provider_attempt_failure(
            &f.source,
            tau_proto::ProviderAttemptFailedReport {
                incomplete_thinking: false,
                dispatch_to_first_semantic_us: None,
                agent_prompt_id: prompt.agent_prompt_id.clone(),
                agent_id: prompt.agent_id,
                category: tau_proto::ProviderRetryCategory::Throttle,
                retry_after_millis: Some(600_000),
                error: None,
                usage: None,
                backend: None,
                provider_response_id: None,
                ws_pool_delta: None,
            },
            Some(cid.clone()),
        );
        assert!(
            !f.h.prompt_coordination
                .provider_admission
                .retries
                .contains_key(&cid)
        );
        assert!(
            !f.h.prompt_coordination
                .prompt_runtime
                .pending_publish_completions
                .contains_key(&cid)
        );
        assert!(
            !f.h.prompt_coordination
                .prompt_runtime
                .agents
                .contains_key(&prompt.agent_prompt_id)
        );
        assert!(!f.cooling());
        assert_eq!(
            event_log_count(&f.h, |event| matches!(
                event,
                Event::ProviderAttemptFailed(_)
            )),
            0
        );
        f.h.shutdown().expect("shutdown");
    }
}

/// Real harness admission/report fixture; no provider scheduler or retry clock.
struct PolicyHarness {
    /// Harness owns every logical retry and its durable successor identity.
    h: Harness,
    /// Configured provider with the finite-attempt capability enabled.
    source: tau_proto::ConnectionId,
    /// Actual directed provider traffic, including Release and Execute.
    frames: Arc<Mutex<Vec<RoutedFrame>>>,
    /// Current provider-process profile generation used by authenticated
    /// reports.
    epoch: u64,
}

impl PolicyHarness {
    /// Starts a capable provider with one current, opaque profile epoch.
    fn new(root: &std::path::Path) -> Self {
        Self::connect(
            quiet_provider_harness(root).expect("harness"),
            "retry-provider",
            1,
        )
    }

    /// Attaches a fresh capable provider to an existing, possibly restored
    /// harness.
    fn connect(mut h: Harness, name: &str, epoch: u64) -> Self {
        let frames = Self::configure_provider(&mut h, name, epoch);
        Self {
            h,
            source: crate::test_connection_id(name),
            frames,
            epoch,
        }
    }

    /// Installs admission before startup can dispatch restored work.
    fn configure_provider(h: &mut Harness, name: &str, epoch: u64) -> Arc<Mutex<Vec<RoutedFrame>>> {
        let frames =
            connect_ready_configured_extension(h, name, name, tau_proto::ClientKind::Provider);
        let source = crate::test_connection_id(name);
        h.extensions
            .entries
            .get_mut(&source)
            .expect("provider")
            .peer_capabilities
            .insert(tau_proto::PeerCapability::ProviderAttemptAdmission);
        h.provider_runtime
            .model_routes
            .insert("test/model".into(), source.clone());
        h.handle_extension_event_inner(
            &source,
            Event::ProviderProfileEpochReported(tau_proto::ProviderProfileEpochReport {
                provider: tau_proto::ProviderName::new("test"),
                profile_epoch: epoch,
            }),
        )
        .expect("profile");
        frames
    }

    /// Starts a manual standalone compaction awaiting its first grant.
    fn compact(&mut self) -> AgentId {
        enable_remote_compaction_for_test_model(&mut self.h);
        let model = self
            .h
            .provider_runtime
            .model_info
            .get_mut(&"test/model".into())
            .expect("model");
        model.supports_compaction = false;
        model.supports_standalone_compaction = true;
        model.standalone_compaction_threshold = Some(tau_proto::TokenCount::new(900));
        let compact = ensure_test_user_agent(&mut self.h);
        let agent_id = durable_agent_id_for_conversation(&self.h, &compact);
        self.h.handle_compact_request(
            crate::harness::harness_connection_id(),
            test_session_id("s1"),
            Some(&agent_id),
        );
        compact
    }

    /// Creates a distinct ordinary owner, initially waiting for preparation.
    fn ordinary(&mut self) -> AgentId {
        let cid = self.h.create_durable_user_agent(
            self.h.session_runtime.current_session_id.clone(),
            &self.h.config.selected_role.clone(),
        );
        self.h
            .dispatch_prompt_for_agent(&cid, PendingPrompt::user("work".to_owned()))
            .expect("dispatch");
        cid
    }

    /// Returns the current content-free ownership token, not a prompt payload.
    #[track_caller]
    fn request(&self, cid: &AgentId) -> tau_proto::ProviderAttemptPreparation {
        self.h.prompt_coordination.provider_admission.pending[cid]
            .request
            .clone()
    }

    /// Delivers one exact stage through authenticated report intake.
    fn stage(
        &mut self,
        request: &tau_proto::ProviderAttemptPreparation,
        stage: tau_proto::ProviderAttemptAdmissionStage,
    ) {
        report_admission(&mut self.h, &self.source, request, self.epoch, stage);
    }

    /// Completes the real handshake; callers assert whether Execute is allowed.
    fn admit(&mut self, request: &tau_proto::ProviderAttemptPreparation) {
        self.stage(request, tau_proto::ProviderAttemptAdmissionStage::Prepared);
        self.stage(request, tau_proto::ProviderAttemptAdmissionStage::Ready);
    }

    /// Reports one finite failure without creating or scheduling a successor.
    fn fail(
        &mut self,
        request: &tau_proto::ProviderAttemptPreparation,
        category: tau_proto::ProviderRetryCategory,
        hint: Option<u64>,
    ) {
        self.fail_prompt(&request.agent_prompt_id, &request.agent_id, category, hint);
    }

    /// Reports failures for either legacy or admission-capable prompts.
    fn fail_prompt(
        &mut self,
        prompt: &AgentPromptId,
        agent: &tau_proto::AgentId,
        category: tau_proto::ProviderRetryCategory,
        hint: Option<u64>,
    ) {
        self.h
            .handle_extension_event_inner(
                &self.source,
                Event::ProviderAttemptFailedReported(tau_proto::ProviderAttemptFailedReport {
                    incomplete_thinking: false,
                    dispatch_to_first_semantic_us: None,
                    agent_prompt_id: prompt.clone(),
                    agent_id: agent.clone(),
                    category,
                    retry_after_millis: hint,
                    error: None,
                    usage: None,
                    backend: None,
                    provider_response_id: None,
                    ws_pool_delta: None,
                }),
            )
            .expect("finite failure");
    }

    /// Reads only prompts actually delivered in finite Execute frames.
    fn executions(&self, cid: &AgentId) -> Vec<tau_proto::AgentPromptCreated> {
        let id = durable_agent_id_for_conversation(&self.h, cid);
        self.frames
            .lock()
            .expect("frames")
            .iter()
            .filter_map(|frame| match peel_inner_event(&frame.frame) {
                Some(Event::AgentProviderAttemptExecuteRequested(execute))
                    if execute.prompt.agent_id == id =>
                {
                    Some(execute.prompt.clone())
                }
                _ => None,
            })
            .collect()
    }

    /// Checks externally visible relinquishment of one bounded worker grant.
    fn released(&self, request: &tau_proto::ProviderAttemptPreparation) -> bool {
        self.release_count(request) != 0
    }

    fn release_count(&self, request: &tau_proto::ProviderAttemptPreparation) -> usize {
        self.frames
            .lock()
            .expect("frames")
            .iter()
            .filter(|frame| {
                matches!(
                    peel_inner_event(&frame.frame),
                    Some(Event::AgentProviderAttemptReleaseRequested(release))
                        if release.admission_id == request.admission_id
                )
            })
            .count()
    }

    /// Reads the scheduler wake that must bound further provider contact.
    fn deadline(&self, cid: &AgentId) -> Instant {
        self.h
            .prompt_coordination
            .provider_admission
            .deadlines
            .iter()
            .find_map(|(due, owner)| (owner == cid).then_some(*due))
            .expect("parked deadline")
    }

    /// Reports success through normal source and canonical terminal validation.
    fn succeed(&mut self, cid: &AgentId) {
        let prompt = self.executions(cid).pop().expect("executing prompt");
        // The shared helper builds an ordinary assistant EndTurn too; its
        // standalone name does not attach any compaction-specific authority.
        let response = standalone_compaction_success_response(&prompt, "done");
        self.h
            .handle_extension_event_inner(
                &self.source,
                Event::ProviderResponseFinishedReported(response.into()),
            )
            .expect("successful finite report");
    }

    /// Observes public cooldown admission, not private evidence-map contents.
    fn cooling(&self) -> bool {
        self.h
            .provider_profile_is_cooling(&self.source, &tau_proto::ProviderName::new("test"))
    }
}

/// Only the exhausted fifth failure carries shared evidence. This prevents an
/// early terminal-budget branch from discarding the new peer cooldown while
/// also proving that exhausted compaction never obtains a sixth execution.
#[test]
fn exhausted_fifth_standalone_failure_still_blocks_a_prepared_peer() {
    check_exhausted_peer(false);
}

#[test]
fn rejected_idle_cancel_preserves_parked_peer_wake() {
    check_exhausted_peer(true);
}

fn check_exhausted_peer(cancel: bool) {
    let temp = TempDir::new().expect("temp");
    let mut f = PolicyHarness::new(temp.path());
    let compact = f.compact();
    let peer = f.ordinary();
    let peer_request = f.request(&peer);
    f.stage(
        &peer_request,
        tau_proto::ProviderAttemptAdmissionStage::Prepared,
    );

    for ordinal in 1..=4 {
        let request = f.request(&compact);
        assert_eq!(request.attempt.get(), ordinal);
        assert_eq!(
            request.operation,
            tau_proto::PromptOperation::StandaloneCompaction
        );
        f.admit(&request);
        f.fail(&request, tau_proto::ProviderRetryCategory::Transport, None);
        assert!(!f.cooling(), "first four failures must not seed evidence");
        make_retry_due(&mut f.h, &compact);
    }
    let fifth = f.request(&compact);
    assert_eq!(fifth.attempt.get(), 5);
    f.admit(&fifth);
    let before_failure = Instant::now();
    f.fail(
        &fifth,
        tau_proto::ProviderRetryCategory::Throttle,
        Some(600_000),
    );
    assert!(f.cooling());
    assert!(
        !f.h.prompt_coordination
            .provider_admission
            .retries
            .contains_key(&compact)
    );
    assert_eq!(f.executions(&compact).len(), 5);
    assert_eq!(
        event_log_count(&f.h, |event| matches!(
            event,
            Event::AgentStandaloneCompactionFailed(failed)
                if failed.agent_id == fifth.agent_id
                    && failed.reason == tau_proto::StandaloneCompactionFailureReason::TransientCompactionExhausted
        )),
        1
    );
    assert_eq!(
        event_log_count(&f.h, |event| matches!(
            event,
            Event::ProviderStandaloneExecutionAccounted(_)
        )),
        5
    );
    assert_eq!(
        event_log_count(&f.h, |event| matches!(
            event,
            Event::ProviderStandaloneExecutionAccounted(accounted)
                if accounted.agent_prompt_id == fifth.agent_prompt_id
                    && accounted.logical_attempt.get() == 5
        )),
        1
    );

    f.stage(
        &peer_request,
        tau_proto::ProviderAttemptAdmissionStage::Ready,
    );
    assert!(f.released(&peer_request));
    assert!(f.executions(&peer).is_empty());
    assert!(f.deadline(&peer) >= before_failure + Duration::from_secs(600));
    let due = f.deadline(&peer);
    if cancel {
        let (ui, mut reader) = lifecycle::connect_socket_ui(&mut f.h);
        f.h.handle_cancel_prompt(
            &ui,
            &tau_proto::UiCancelPrompt {
                session_id: f.h.session_runtime.current_session_id.clone(),
                target_agent_id: Some(peer_request.agent_id.clone()),
                agent_prompt_id: None,
            },
        );
        assert_eq!(
            lifecycle::read_notice(&mut reader).message,
            "no active turn to cancel"
        );
        assert_eq!(f.request(&peer), peer_request);
        assert_eq!(f.h.next_provider_retry_deadline(), Some(due));
        assert_eq!(f.release_count(&peer_request), 1);
    }
    f.h.process_provider_retry_deadlines(before_failure + Duration::from_secs(599));
    assert_eq!(f.request(&peer).admission_id, peer_request.admission_id);
    assert!(f.executions(&peer).is_empty());
    f.h.process_provider_retry_deadlines(due);
    let fresh = f.request(&peer);
    assert_ne!(fresh.admission_id, peer_request.admission_id);
    assert_eq!(fresh.agent_prompt_id, peer_request.agent_prompt_id);
    f.stage(
        &peer_request,
        tau_proto::ProviderAttemptAdmissionStage::Ready,
    );
    assert!(f.executions(&peer).is_empty());
    // The scheduler's synthetic time does not advance the live profile clock.
    cooldown::rotate_profile(&mut f);
    f.admit(&fresh);
    assert_eq!(f.executions(&peer).len(), 1);
    assert_eq!(f.executions(&compact).len(), 5);
    f.h.shutdown().expect("shutdown");
}

/// Usage reset estimates do not suppress policy probes. Trusted throttle hints
/// instead remain shared lower bounds, while a nonsharing transport hint
/// delays only its own durable retry and never blocks a profile peer.
#[test]
fn trusted_hints_and_usage_estimates_obey_distinct_harness_boundaries() {
    let hint_millis = 419_322_000;
    for category in [
        tau_proto::ProviderRetryCategory::UsageWindow,
        tau_proto::ProviderRetryCategory::Throttle,
        tau_proto::ProviderRetryCategory::Transport,
    ] {
        let temp = TempDir::new().expect("temp");
        let mut f = PolicyHarness::new(temp.path());
        let owner = f.ordinary();
        let first = f.request(&owner);
        f.admit(&first);
        let peer = f.ordinary();
        let peer_request = f.request(&peer);
        f.stage(
            &peer_request,
            tau_proto::ProviderAttemptAdmissionStage::Prepared,
        );
        let before = Instant::now();
        f.fail(&first, category, Some(hint_millis));
        let after = Instant::now();
        let retained_delay = f.h.prompt_coordination.provider_admission.retries[&owner]
            .failed
            .retry
            .delay_millis;
        f.stage(
            &peer_request,
            tau_proto::ProviderAttemptAdmissionStage::Ready,
        );
        match category {
            tau_proto::ProviderRetryCategory::UsageWindow => {
                assert!(retained_delay <= 1_800_000);
                assert!(f.released(&peer_request));
                assert!(f.executions(&peer).is_empty());
                assert!(f.deadline(&peer) <= after + Duration::from_secs(1805));
            }
            tau_proto::ProviderRetryCategory::Throttle => {
                // The owner's durable delay is independent of the mutable
                // shared lower bound. Assert the peer contact deadline instead.
                assert!(retained_delay <= 60_000);
                assert!(f.released(&peer_request));
                assert!(f.executions(&peer).is_empty());
                assert!(f.deadline(&peer) >= before + Duration::from_millis(hint_millis));
            }
            tau_proto::ProviderRetryCategory::Transport => {
                assert!(retained_delay >= hint_millis);
                assert!(!f.cooling());
                assert!(!f.released(&peer_request));
                assert_eq!(f.executions(&peer).len(), 1);
            }
            _ => unreachable!("test category"),
        }
        f.h.shutdown().expect("shutdown");
    }
}

/// A manual probe captures cooldown authority at Prepared. A later failure
/// invalidates that authority even when its shorter hint cannot shorten the
/// retained lower bound. Reversing the two events supplies the positive oracle.
#[test]
fn successful_manual_probe_clears_only_the_generation_it_prepared_against() {
    for newer_failure_after_prepared in [false, true] {
        let temp = TempDir::new().expect("temp");
        let mut f = PolicyHarness::new(temp.path());
        let owner = f.ordinary();
        let first = f.request(&owner);
        f.admit(&first);
        let other = f.ordinary();
        let other_request = f.request(&other);
        // Both attempts must really execute before the first shared failure.
        f.admit(&other_request);
        let first_failure_at = Instant::now();
        f.fail(
            &first,
            tau_proto::ProviderRetryCategory::Throttle,
            Some(600_000),
        );
        assert!(f.h.retry_provider_attempt_now(&owner, Some(&first.agent_prompt_id)));
        let probe = f.request(&owner);
        assert!(matches!(
            &probe.mode,
            tau_proto::ProviderAttemptPreparationMode::Manual { previous_agent_prompt_id }
                if previous_agent_prompt_id == &first.agent_prompt_id
        ));
        if !newer_failure_after_prepared {
            f.fail(
                &other_request,
                tau_proto::ProviderRetryCategory::Throttle,
                Some(60_000),
            );
        }
        f.stage(&probe, tau_proto::ProviderAttemptAdmissionStage::Prepared);
        if newer_failure_after_prepared {
            f.fail(
                &other_request,
                tau_proto::ProviderRetryCategory::Throttle,
                Some(60_000),
            );
        }
        f.stage(&probe, tau_proto::ProviderAttemptAdmissionStage::Ready);
        assert_eq!(f.executions(&owner).len(), 2, "manual bypass must execute");
        let peer = f.ordinary();
        let parked = f.request(&peer);
        f.admit(&parked);
        assert!(f.released(&parked));
        assert!(f.executions(&peer).is_empty());
        assert!(
            f.deadline(&peer) >= first_failure_at + Duration::from_secs(600),
            "newer shorter evidence shortened the retained lower bound"
        );
        f.succeed(&owner);
        if newer_failure_after_prepared {
            assert!(f.cooling(), "stale successful probe cleared newer evidence");
            assert_eq!(f.request(&peer).admission_id, parked.admission_id);
            f.stage(&parked, tau_proto::ProviderAttemptAdmissionStage::Ready);
            assert!(f.executions(&peer).is_empty());
        } else {
            assert!(!f.cooling(), "current-generation success did not recover");
            assert_eq!(f.request(&peer).admission_id, parked.admission_id);
            f.h.process_provider_retry_deadlines(f.deadline(&peer));
            let refreshed = f.request(&peer);
            assert_ne!(refreshed.admission_id, parked.admission_id);
            assert_eq!(refreshed.agent_prompt_id, parked.agent_prompt_id);
            f.admit(&refreshed);
            assert_eq!(f.executions(&peer).len(), 1);
        }
        f.h.shutdown().expect("shutdown");
    }
}

/// A transport success whose canonical output cannot be admitted is not a
/// successful cooldown probe. Other episodes keep their exact deadline.
#[test]
fn oversized_manual_probe_does_not_release_shared_cooldown() {
    let temp = TempDir::new().expect("temp");
    let mut f = PolicyHarness::new(temp.path());
    let owner = f.ordinary();
    let first = f.request(&owner);
    f.admit(&first);
    f.fail(
        &first,
        tau_proto::ProviderRetryCategory::Throttle,
        Some(600_000),
    );
    assert!(f.h.retry_provider_attempt_now(&owner, Some(&first.agent_prompt_id)));
    let probe = f.request(&owner);
    f.admit(&probe);
    let peer = f.ordinary();
    let parked = f.request(&peer);
    f.admit(&parked);
    let deadline = f.deadline(&peer);
    let prompt = f.executions(&owner).pop().expect("executing probe");
    // Leave room for the report envelope, but not the captured model ID that
    // the harness attaches to the canonical usage. The compact failure fits.
    const HEADROOM: usize = 8 * 1024;
    let mut response = standalone_compaction_success_response(
        &prompt,
        &"x".repeat(tau_proto::MAX_SEMANTIC_MESSAGE_BYTES as usize - HEADROOM),
    );
    response.usage = Some(tau_proto::ProviderTokenUsage {
        response_received_tokens: 7,
        ..Default::default()
    });
    f.h.prompt_coordination.prompt_runtime.models.insert(
        prompt.agent_prompt_id.clone(),
        format!("test/{}", "m".repeat(2 * HEADROOM))
            .parse()
            .expect("model"),
    );
    let report = Event::ProviderResponseFinishedReported(response.into());
    let (report, fits) = crate::harness::measure_provider_terminal(report);
    assert!(fits, "the provider report itself must fit");
    f.h.handle_extension_event_inner(&f.source, report)
        .expect("finish probe");
    assert!(f.cooling());
    assert_eq!(f.deadline(&peer), deadline);
    assert!(f.executions(&peer).is_empty());
    let events = event_log_events(&f.h);
    let mut terminals = events.iter().filter_map(|event| match event {
        Event::ProviderResponseFinished(finished)
            if finished.agent_prompt_id == prompt.agent_prompt_id =>
        {
            Some(finished)
        }
        _ => None,
    });
    let terminal = terminals.next().expect("size failure");
    assert!(terminals.next().is_none());
    assert_eq!(
        terminal.failure_kind,
        Some(tau_proto::ProviderFailureKind::OutputTooLarge)
    );
    assert_eq!(
        terminal
            .usage
            .as_ref()
            .expect("known usage")
            .response_received_tokens,
        7
    );
    assert!(terminal.output_items.is_empty());
    assert!(terminal.automatic_compaction_decision.is_none());
    assert_eq!(f.executions(&owner).len(), 2);
    f.h.shutdown().expect("shutdown");
}

/// Manual and timer delivery cannot claim a reserved successor twice. Once the
/// timer starts preparation, the job has left its delayed owner even before
/// Execute; a manual request must report not parked instead of taking it again.
#[test]
fn manual_and_timer_claim_one_successor_across_preparation_and_execution() {
    for order in [
        "manual-first",
        "timer-prepared-first",
        "timer-executed-first",
    ] {
        let temp = TempDir::new().expect("temp");
        let mut f = PolicyHarness::new(temp.path());
        let owner = f.ordinary();
        let first = f.request(&owner);
        f.admit(&first);
        f.fail(&first, tau_proto::ProviderRetryCategory::Transport, None);
        let debt = f.h.prompt_coordination.provider_admission.retries[&owner]
            .failed
            .clone();
        match order {
            "manual-first" => {
                assert!(f.h.retry_provider_attempt_now(&owner, Some(&first.agent_prompt_id)));
                let request = f.request(&owner);
                assert!(!f.h.retry_provider_attempt_now(&owner, Some(&first.agent_prompt_id)));
                f.h.process_provider_retry_deadlines(Instant::now() + Duration::from_secs(3600));
                assert_eq!(f.request(&owner).admission_id, request.admission_id);
                f.admit(&request);
            }
            "timer-prepared-first" => {
                make_retry_due(&mut f.h, &owner);
                let timer = f.request(&owner);
                f.stage(&timer, tau_proto::ProviderAttemptAdmissionStage::Prepared);
                assert!(
                    !f.h.retry_provider_attempt_now(&owner, Some(&first.agent_prompt_id)),
                    "timer already transferred this delayed obligation to preparation"
                );
                assert_eq!(f.request(&owner).admission_id, timer.admission_id);
                assert!(!f.released(&timer));
                f.stage(&timer, tau_proto::ProviderAttemptAdmissionStage::Ready);
            }
            "timer-executed-first" => {
                make_retry_due(&mut f.h, &owner);
                let timer = f.request(&owner);
                f.admit(&timer);
                assert!(!f.h.retry_provider_attempt_now(&owner, Some(&first.agent_prompt_id)));
            }
            _ => unreachable!("test order"),
        }
        let current = f.request(&owner);
        assert_eq!(
            current.agent_prompt_id,
            debt.retry.successor_agent_prompt_id
        );
        assert_eq!(current.episode_id, debt.retry.episode_id);
        assert_eq!(current.attempt.get(), 2);
        f.stage(&current, tau_proto::ProviderAttemptAdmissionStage::Ready);
        f.h.process_provider_retry_deadlines(Instant::now() + Duration::from_secs(3600));
        let executions = f.executions(&owner);
        assert_eq!(executions.len(), 2, "{order}");
        assert_ne!(executions[0].agent_prompt_id, executions[1].agent_prompt_id);
        assert_eq!(
            executions[1].agent_prompt_id,
            debt.retry.successor_agent_prompt_id
        );
        assert_eq!(
            event_log_count(&f.h, |event| matches!(
                event,
                Event::AgentPromptStarted(started)
                    if started.agent_prompt_id == debt.retry.successor_agent_prompt_id
            )),
            1,
            "{order}"
        );
        f.h.shutdown().expect("shutdown");
    }
}
